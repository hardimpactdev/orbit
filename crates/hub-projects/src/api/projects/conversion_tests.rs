//! One-way conversion of a `generic` Project to a repository Project through `project:update`,
//! checked over the public update and show routes.

use laravel::Application;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, instances as idb};

const P: &str = "/api/v1/projects";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

/// A complete conversion request for a monorepo rooted at `Mac`.
fn conversion() -> Value {
    json!({
        "type": "monorepo",
        "repository_url": "https://github.com/acme/vault.git",
        "source_access": "github_app",
        "default_branch": "main",
        "root": "Mac",
    })
}

async fn patch(s: &TestState, slug: &str, body: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, &format!("{P}/{slug}"), Some(body)).await
}

async fn show(s: &TestState, slug: &str) -> Value {
    let (status, body) = call(s, Method::GET, &format!("{P}/{slug}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"].clone()
}

/// A generic Project `vault` with a chosen name, code and instructions; answers its record.
async fn generic(s: &TestState) -> Value {
    let (status, body) = call(
        s,
        Method::POST,
        P,
        Some(json!({
            "slug": "vault", "type": "generic", "name": "Vault", "code": "VLT",
            "instructions": "Keep notes short.",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["data"].clone()
}

/// Asserts a refusal with `status` and `code` and that the Project reads back unchanged.
async fn refused(s: &TestState, body: Value, status: StatusCode, error: &str, before: &Value) {
    let (got, reply) = patch(s, "vault", body.clone()).await;
    assert_eq!((got, code(&reply)), (status, error), "{body} -> {reply}");
    assert_eq!(
        &show(s, "vault").await,
        before,
        "{body} changed the Project"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_generic_project_converts_in_place_and_a_retry_changes_nothing(app: Application) {
    let s = state(&app).await;
    let before = generic(&s).await;

    let (status, body) = patch(&s, "vault", conversion()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let after = show(&s, "vault").await;
    assert_eq!(body["data"], after);
    for field in [
        "id",
        "slug",
        "code",
        "name",
        "instructions",
        "node",
        "created_at",
    ] {
        assert_eq!(after[field], before[field], "{field}");
    }
    assert_eq!(after["type"], "monorepo");
    assert_eq!(after["repository_url"], "https://github.com/acme/vault.git");
    assert_eq!(after["source_access"], "github_app");
    assert_eq!(after["default_branch"], "main");
    assert_eq!(after["root"], "Mac");

    // An identical retry is an ordinary update of the repository Project.
    let (status, again) = patch(&s, "vault", conversion()).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["id"], before["id"]);
    let mut settled = show(&s, "vault").await;
    let mut expected = after.clone();
    settled.as_object_mut().unwrap().remove("updated_at");
    expected.as_object_mut().unwrap().remove("updated_at");
    assert_eq!(settled, expected);
    let (_, list) = call(&s, Method::GET, P, None).await;
    assert_eq!(list["data"].as_array().unwrap().len(), 1, "{list}");

    // The reverse stays refused.
    let (status, reply) = patch(&s, "vault", json!({"type": "generic"})).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed")
    );
    assert!(reply["error"]["details"]["type"].is_array(), "{reply}");
    assert_eq!(show(&s, "vault").await["type"], "monorepo");
}

#[laravel::test(app = crate::app::testing)]
async fn an_incomplete_or_mixed_conversion_changes_nothing(app: Application) {
    let s = state(&app).await;
    let before = generic(&s).await;
    let unprocessable = StatusCode::UNPROCESSABLE_ENTITY;

    for field in [
        "type",
        "repository_url",
        "source_access",
        "default_branch",
        "root",
    ] {
        let mut body = conversion();
        body.as_object_mut().unwrap().remove(field);
        let (status, reply) = patch(&s, "vault", body).await;
        assert_eq!((status, code(&reply)), (unprocessable, "validation.failed"));
        // Without the type every source field is refused; otherwise the missing one is named.
        let named = if field == "type" { "root" } else { field };
        assert!(reply["error"]["details"][named].is_array(), "{reply}");
        assert_eq!(show(&s, "vault").await, before);
    }
    // A repository URL alone never attaches a repository.
    let lone = json!({"repository_url": "https://github.com/acme/vault.git"});
    refused(&s, lone, unprocessable, "validation.failed", &before).await;

    let invalid = [
        ("root", json!("./Mac")),
        ("root", json!("../Mac")),
        ("repository_url", json!("ftp://example.com/vault.git")),
        ("source_access", json!("token")),
        ("default_branch", json!("bad..branch")),
        ("type", json!("not-a-type")),
    ];
    for (field, value) in invalid {
        let mut body = conversion();
        body[field] = value;
        refused(&s, body, unprocessable, "validation.failed", &before).await;
    }
    // The checkout root `.` is a package's or a monorepo's root only.
    let mut app_root = conversion();
    app_root["type"] = json!("laravel-app");
    app_root["root"] = json!(".");
    refused(&s, app_root, unprocessable, "validation.failed", &before).await;
    // GitHub CLI access needs a github.com repository, as on create.
    let mut gitlab = conversion();
    gitlab["repository_url"] = json!("https://gitlab.com/acme/vault.git");
    gitlab["source_access"] = json!("gh_cli");
    refused(&s, gitlab, unprocessable, "validation.failed", &before).await;

    // Every other field waits for its own request; code keeps its own refusal.
    let others = [
        ("name", json!("Vault 2")),
        ("slug", json!("vault2")),
        ("instructions", json!("Other.")),
        ("mail", json!("project")),
        ("nested_fleet", Value::Null),
    ];
    for (field, value) in others {
        let mut body = conversion();
        body[field] = value;
        refused(&s, body, unprocessable, "validation.failed", &before).await;
    }
    let mut with_code = conversion();
    with_code["code"] = json!("VAU");
    refused(
        &s,
        with_code,
        unprocessable,
        "project.code_update_separate",
        &before,
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_conversion_keeps_repository_ownership_unique(app: Application) {
    let s = state(&app).await;
    let (status, body) = call(
        &s,
        Method::POST,
        P,
        Some(json!({
            "slug": "owner", "type": "laravel-app",
            "repository_url": "https://github.com/acme/vault.git", "root": "public",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let before = generic(&s).await;
    // Another spelling of the same repository is the same repository.
    let mut same = conversion();
    same["repository_url"] = json!("git@github.com:acme/vault");
    let conflict = StatusCode::CONFLICT;
    refused(
        &s,
        same,
        conflict,
        "project.repository_identity_conflict",
        &before,
    )
    .await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_conversion_waits_for_a_free_project(app: Application) {
    let s = state(&app).await;
    db::insert_node("mac", "h", &[], Utc::now()).await.unwrap();
    let (status, body) = call(
        &s,
        Method::POST,
        P,
        Some(json!({"slug": "machine", "type": "generic", "node": "mac"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let assigned = show(&s, "machine").await;
    let (status, reply) = patch(&s, "machine", conversion()).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::CONFLICT, "project.type_in_use")
    );
    assert_eq!(show(&s, "machine").await, assigned);

    // An Instance in any state holds the Project, even a failed one.
    let before = generic(&s).await;
    let instance = idb::insert(
        &idb::NewInstance {
            project_id: before["id"].as_i64().unwrap(),
            node: "mac".into(),
            worker_node: None,
            name: "old".into(),
            branch: None,
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(instance.id, idb::status::FAILED, Utc::now())
        .await
        .unwrap();
    let conflict = StatusCode::CONFLICT;
    refused(&s, conversion(), conflict, "project.type_in_use", &before).await;
}

#[laravel::test(app = crate::app::testing)]
async fn ordinary_generic_updates_are_unchanged(app: Application) {
    let s = state(&app).await;
    generic(&s).await;
    let (status, body) = patch(
        &s,
        "vault",
        json!({"type": "generic", "name": "Vault notes", "code": "VNO", "instructions": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let shown = show(&s, "vault").await;
    assert_eq!(shown["type"], "generic");
    assert_eq!(shown["name"], "Vault notes");
    assert_eq!(shown["code"], "VNO");
    assert_eq!(shown["instructions"], Value::Null);
    assert_eq!(shown["repository_url"], Value::Null);
    // Updates without `icon` need no icon revision and leave both as they were.
    assert_eq!(shown["icon"], Value::Null);
    assert_eq!(shown["icon_revision"], 0);
    // `type: "generic"` with a source field is still not a conversion.
    let (status, reply) = patch(&s, "vault", json!({"type": "generic", "root": "Mac"})).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed")
    );
}
