//! A `generic` Project with Documents, a macOS task runner and task history becomes a repository Project in place
//! through `project:update`. Open tasks hold it through the extension boundary, whatever the Tasks switch says.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use super::{code, create, show};
use crate::api::tests::{TestState, call, state};
use crate::db;

const VAULT: &str = "/api/v1/projects/vault";

fn conversion() -> Value {
    json!({
        "type": "monorepo",
        "repository_url": "https://github.com/acme/vault.git",
        "source_access": "github_app",
        "default_branch": "main",
        "root": "Mac",
    })
}

async fn get(s: &TestState, path: &str) -> Value {
    let (status, body) = call(s, Method::GET, path, None).await;
    assert_eq!(status, StatusCode::OK, "{path}: {body}");
    body["data"].clone()
}

async fn sql(statement: &'static str, id: i64) {
    db::sql(statement)
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
}

/// The Project's documents, document versions and tasks, as stored.
async fn held_rows(project: i64) -> Vec<i64> {
    let mut counts = Vec::new();
    for statement in [
        "SELECT COUNT(*) FROM project_document_entries WHERE project_id = ?1",
        "SELECT COUNT(*) FROM project_document_versions v
           JOIN project_document_entries e ON e.id = v.entry_id WHERE e.project_id = ?1",
        "SELECT COUNT(*) FROM tasks WHERE project_id = ?1",
        "SELECT COUNT(*) FROM task_project_settings WHERE project_id = ?1",
    ] {
        let count = db::sql(statement)
            .unwrap()
            .bind(project)
            .scalar::<i64>()
            .await
            .unwrap();
        counts.push(count.unwrap_or_default());
    }
    counts
}

/// A generic Project `vault` with one versioned Document, a macOS task runner, an orchestration setting, an ended
/// task and an open one. Answers its record and the open task's id.
async fn vault(s: &TestState) -> (Value, i64) {
    for slug in ["ai-router", "tasks", "documents"] {
        let path = format!("/api/v1/extensions/{slug}/enable");
        let (status, body) = call(s, Method::POST, &path, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    db::insert_node("nick", "10.44.0.20", &[], Utc::now())
        .await
        .unwrap();
    db::node_settings::set_platform("nick", "macos")
        .await
        .unwrap();
    let (status, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({"slug": "vault", "type": "generic", "name": "Vault", "instructions": "Be brief."})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let project = body["data"]["id"].as_i64().unwrap();
    // A retired scope setting remains in SQLite across conversion.
    sql(
        "INSERT INTO task_project_settings (project_id, implementer_agent, reviewer_agent, updated_at)
         VALUES (?1,'per_subtask','per_task_group','t')",
        project,
    )
    .await;
    let settings = json!({
        "task_runner": {"node": "nick", "vm_template": "nick-vm"},
    });
    let (status, body) = call(s, Method::PATCH, VAULT, Some(settings)).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    db::transaction(async |tx| {
        tx.query(
            "INSERT INTO project_document_entries
                  (id, project_id, kind, name, revision, current_version_id, created_at, updated_at)
                  VALUES (1, ?1, 'file', 'notes.txt', 2, 20, 't', 't')",
        )
        .bind(project)
        .insert()
        .await?;
        tx.query(
            "INSERT INTO project_document_versions
                  (id, entry_id, number, media_type, size_bytes, sha256, storage_key, created_at)
                  VALUES (10, 1, 1, 'text/plain', 0, 'old', 'old-key', 't'),
                         (20, 1, 2, 'text/plain', 0, 'new', 'new-key', 't')",
        )
        .insert()
        .await?;
        Ok(())
    })
    .await
    .unwrap();

    let mut ids = Vec::new();
    for title in ["Ended", "Open"] {
        let (status, body) = create(
            s,
            json!({"project_id": project, "title": title, "brief":"b","objectives":super::command()}),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        ids.push(body["data"]["id"].as_i64().unwrap());
    }
    sql(
        "UPDATE tasks SET status = 'completed' WHERE id = ?1",
        ids[0],
    )
    .await;
    (get(s, VAULT).await, ids[1])
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn a_generic_project_keeps_documents_tasks_and_settings_through_conversion(app: Application) {
    let s = state(&app).await;
    let (before, open) = vault(&s).await;
    let project = before["id"].as_i64().unwrap();
    let rows = held_rows(project).await;
    assert_eq!(rows, [1, 2, 2, 1]);
    let versions = get(&s, "/api/v1/projects/vault/documents/1/versions").await;

    // An open task holds the Project even while Tasks is off; the refusal comes after every other check passed and
    // leaves nothing behind.
    db::extensions::set("tasks", false).await.unwrap();
    let (status, body) = call(&s, Method::PATCH, VAULT, Some(conversion())).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project.type_in_use"),
        "{body}"
    );
    assert_eq!(held_rows(project).await, rows);
    db::extensions::set("tasks", true).await.unwrap();
    assert_eq!(get(&s, VAULT).await, before);

    // Once the task has ended the conversion goes through, still with Tasks off.
    db::extensions::set("tasks", false).await.unwrap();
    sql("UPDATE tasks SET status = 'cancelled' WHERE id = ?1", open).await;
    let (status, body) = call(&s, Method::PATCH, VAULT, Some(conversion())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    db::extensions::set("tasks", true).await.unwrap();

    let after = get(&s, VAULT).await;
    for field in [
        "id",
        "slug",
        "code",
        "name",
        "instructions",
        "task_runner",
        "created_at",
    ] {
        assert_eq!(after[field], before[field], "{field}");
    }
    assert_eq!(after["type"], "monorepo");
    assert_eq!(after["root"], "Mac");
    assert_eq!(held_rows(project).await, rows);
    assert_eq!(
        get(&s, "/api/v1/projects/vault/documents/1/versions").await,
        versions
    );
    let ended = show(&s, &json!(open)).await;
    assert_eq!(ended["status"], "cancelled");
    assert_eq!(ended["project"]["id"], project);

    // A retry is an ordinary update of the repository Project and leaves one Project.
    let (status, body) = call(&s, Method::PATCH, VAULT, Some(conversion())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], project);
    assert_eq!(
        get(&s, "/api/v1/projects").await.as_array().unwrap().len(),
        1
    );
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn an_extension_setting_cannot_ride_along_with_a_conversion(app: Application) {
    let s = state(&app).await;
    let (before, _) = vault(&s).await;
    let mut body = conversion();
    body["task_runner"] = Value::Null;
    let (status, reply) = call(&s, Method::PATCH, VAULT, Some(body)).await;
    assert_eq!(
        (status, code(&reply)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed"),
        "{reply}"
    );
    assert!(
        reply["error"]["details"]["task_runner"].is_array(),
        "{reply}"
    );
    assert_eq!(get(&s, VAULT).await, before);
}
