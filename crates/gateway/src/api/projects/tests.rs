//! Project and process definition handler tests against an in-memory database.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use super::refuse_with_instances;
use crate::api::tests::{call, state};
use crate::{AppState, db};

const P: &str = "/api/v1/projects";

fn laravel(slug: &str) -> Value {
    json!({
        "slug": slug,
        "type": "laravel-app",
        "repository_url": format!("https://github.com/acme/{slug}.git"),
        "root": "public",
    })
}

async fn create(s: &AppState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, P, Some(body)).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[tokio::test]
async fn create_records_the_project_and_retries_answer_200() {
    let s = state().await;
    let (status, body) = create(&s, laravel("orbit")).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let p = &body["data"];
    assert_eq!(p["slug"], "orbit");
    assert_eq!(p["name"], "orbit");
    assert_eq!(p["code"], "ORB");
    assert_eq!(p["type"], "laravel-app");
    assert_eq!(p["source_access"], "github_app");
    assert_eq!(p["default_branch"], Value::Null);
    assert_eq!(p["node"], Value::Null);
    assert!(p.get("repository_identity").is_none());

    let (status, again) = create(&s, laravel("orbit")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again["data"]["id"], p["id"]);

    let mut changed = laravel("orbit");
    changed["root"] = json!("web");
    let (status, body) = create(&s, changed).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "project.identity_conflict");
}

#[tokio::test]
async fn create_refuses_conflicts() {
    let s = state().await;
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::CREATED);

    let mut same_repo = laravel("other");
    same_repo["repository_url"] = json!("git@github.com:acme/orbit");
    let (status, body) = create(&s, same_repo).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "project.repository_identity_conflict");

    let mut same_code = laravel("other");
    same_code["code"] = json!("ORB");
    let (status, body) = create(&s, same_code).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "project.code_conflict");

    // Without a code, a taken suggestion moves on to the first free code.
    let (status, body) = create(&s, laravel("orbital")).await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["data"]["code"], "AAA");
}

#[tokio::test]
async fn create_validates_fields() {
    let s = state().await;
    let cases = [
        json!({"type": "laravel-app"}),
        json!({"slug": "a.b", "type": "generic"}),
        json!({"slug": "a", "type": "rails-app"}),
        json!({"slug": "a", "type": "generic", "code": "ab1"}),
        json!({"slug": "a", "type": "generic", "repository_url": "https://github.com/a/b"}),
        json!({"slug": "a", "type": "laravel-app", "root": "public"}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "http://x/y", "root": "public"}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "https://x/y"}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "https://x/y", "root": "."}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "https://x/y", "root": "public", "default_branch": "a..b"}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "https://gitlab.com/y/z", "root": "public", "source_access": "gh_cli"}),
        json!({"slug": "a", "type": "laravel-app", "repository_url": "https://x/y", "root": "public", "node": "n"}),
        json!({"slug": "a", "type": "generic", "name": ""}),
        json!({"slug": "a", "type": "generic", "task_check": "x"}),
        json!({"slug": 5, "type": "generic"}),
    ];
    for body in cases {
        let (status, res) = create(&s, body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(code(&res), "validation_failed");
    }
    // A package may use the repository root.
    let mut package = laravel("pkg");
    package["type"] = json!("node-package");
    package["root"] = json!(".");
    assert_eq!(create(&s, package).await.0, StatusCode::CREATED);
}

#[tokio::test]
async fn generic_project_names_one_known_node() {
    let s = state().await;
    let (status, body) = create(&s, json!({"slug": "box", "type": "generic", "node": "n1"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    db::insert_node(&s.db.lock().unwrap(), "n1", "h", &[], Utc::now()).unwrap();
    let (status, body) = create(&s, json!({"slug": "box", "type": "generic", "node": "n1"})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["data"]["repository_url"], Value::Null);
    assert_eq!(body["data"]["root"], Value::Null);

    let (status, body) = create(&s, json!({"slug": "box2", "type": "generic", "node": "n1"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "project.node_conflict");

    let (_, body) = call(&s, Method::GET, &format!("{P}?node=n1"), None).await;
    assert_eq!(body["data"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn list_pages_by_name() {
    let s = state().await;
    for slug in ["c", "a", "b"] {
        create(&s, json!({"slug": slug, "type": "generic"})).await;
    }
    let (status, body) = call(&s, Method::GET, &format!("{P}?limit=2"), None).await;
    assert_eq!(status, StatusCode::OK);
    let slugs: Vec<_> = body["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["slug"].clone())
        .collect();
    assert_eq!(slugs, [json!("a"), json!("b")]);
    let cursor = body["meta"]["next_cursor"].as_str().unwrap().to_owned();
    let (_, body) = call(
        &s,
        Method::GET,
        &format!("{P}?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(body["data"][0]["slug"], "c");
    assert_eq!(body["meta"]["next_cursor"], Value::Null);

    let (status, _) = call(&s, Method::GET, &format!("{P}?cursor=zz"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn show_finds_by_slug() {
    let s = state().await;
    create(&s, laravel("orbit")).await;
    let (status, body) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["slug"], "orbit");
    let (status, body) = call(&s, Method::GET, &format!("{P}/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "not_found");
}

#[tokio::test]
async fn update_changes_fields_and_keeps_rules() {
    let s = state().await;
    create(&s, laravel("orbit")).await;
    create(&s, laravel("other")).await;
    let patch = |body: Value| {
        let s = s.clone();
        async move { call(&s, Method::PATCH, &format!("{P}/orbit"), Some(body)).await }
    };

    let (status, body) =
        patch(json!({"name": "Orbit", "default_branch": "main", "root": "web/public"})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "Orbit");
    assert_eq!(body["data"]["default_branch"], "main");
    assert_eq!(body["data"]["root"], "web/public");

    let (status, body) = patch(json!({})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "project.update_required")
    );
    let (status, body) = patch(json!({"code": "NEW", "root": "public"})).await;
    assert_eq!(
        (status, code(&body)),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "project.code_update_separate"
        )
    );
    let (status, body) = patch(json!({"code": "OTH"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project.code_conflict")
    );
    let (status, body) = patch(json!({"slug": "other"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project.slug_conflict")
    );
    let (status, body) = patch(json!({"repository_url": "https://github.com/acme/other"})).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project.repository_identity_conflict")
    );
    for bad in [
        json!({"type": "generic"}),
        json!({"name": null}),
        json!({"root": "."}),
        json!({"unknown": 1}),
    ] {
        let (status, body) = patch(bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    // A package type may switch to the repository root.
    let (status, _) = patch(json!({"type": "laravel-package", "root": "."})).await;
    assert_eq!(status, StatusCode::OK);
    // Leaving the package type needs a web root with it, since . is only a package root.
    let (status, body) = patch(json!({"type": "laravel-app"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // A rename moves the Project to its new slug.
    let (status, _) = patch(json!({"slug": "orbit2"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call(&s, Method::GET, &format!("{P}/orbit2"), None).await.0,
        StatusCode::OK
    );
    assert_eq!(
        call(&s, Method::GET, &format!("{P}/orbit"), None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn generic_update_takes_no_repository_fields() {
    let s = state().await;
    create(&s, json!({"slug": "box", "type": "generic"})).await;
    let (status, _) = call(
        &s,
        Method::PATCH,
        &format!("{P}/box"),
        Some(json!({"root": "public"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("{P}/box"),
        Some(json!({"name": "Box", "code": "BOX"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["code"], "BOX");
}

#[tokio::test]
async fn destroy_removes_the_project_and_its_definitions() {
    let s = state().await;
    create(&s, laravel("orbit")).await;
    let def = json!({"name": "queue", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/usr/bin/php", "artisan", "queue:work"]}});
    let (status, _) = call(
        &s,
        Method::POST,
        &format!("{P}/orbit/process-definitions"),
        Some(def),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = call(&s, Method::DELETE, &format!("{P}/orbit"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["slug"], "orbit");
    assert_eq!(
        call(&s, Method::GET, &format!("{P}/orbit"), None).await.0,
        StatusCode::NOT_FOUND
    );
    // A new Project with the same slug starts without the old definitions.
    create(&s, laravel("orbit")).await;
    let (_, body) = call(
        &s,
        Method::GET,
        &format!("{P}/orbit/process-definitions"),
        None,
    )
    .await;
    assert_eq!(body["data"], json!([]));
}

#[test]
fn destroy_refuses_a_project_with_instances() {
    let err = refuse_with_instances("orbit", 1).unwrap_err();
    assert!(format!("{err:?}").contains("project.has_instances"));
    assert!(refuse_with_instances("orbit", 0).is_ok());
}

// ---- process definitions ----

fn docker_def() -> Value {
    json!({
        "name": "redis",
        "environments": ["production"],
        "spec": {
            "runtime": "docker",
            "image": "redis:7",
            "command": ["redis-server"],
            "environment": {"REDIS_PASSWORD": "s3cret"},
            "ports": ["6379:6379"],
            "volumes": [{"source": "redis-data", "target": "/data"}],
        }
    })
}

#[tokio::test]
async fn process_definitions_round_trip_with_redacted_environment() {
    let s = state().await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/process-definitions");

    let (status, body) = call(&s, Method::POST, &base, Some(docker_def())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let d = &body["data"];
    assert_eq!(d["name"], "redis");
    assert!(d["project_id"].is_i64());
    assert_eq!(d["spec"]["environment"]["REDIS_PASSWORD"], "[REDACTED]");
    assert_eq!(d["spec"]["volumes"][0]["read_only"], false);
    assert!(!body.to_string().contains("s3cret"));

    let (status, body) = call(&s, Method::POST, &base, Some(docker_def())).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "process_definition.name_taken")
    );

    let (_, body) = call(&s, Method::GET, &base, None).await;
    assert_eq!(body["data"][0]["name"], "redis");
    assert!(body["data"][0]["spec"].get("command").is_none());
    assert_eq!(body["meta"]["next_cursor"], Value::Null);

    let (status, body) = call(&s, Method::GET, &format!("{base}/redis"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["spec"]["command"], json!(["redis-server"]));

    // An update sends [REDACTED] to keep a secret and changes only the members it sends.
    let update = json!({"name": "cache", "environments": ["production"], "spec": {
        "environment": {"REDIS_PASSWORD": "[REDACTED]", "EXTRA": "1"}, "ports": ["6380:6379"]}});
    let (status, body) = call(&s, Method::PUT, &format!("{base}/redis"), Some(update)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "cache");
    assert_eq!(body["data"]["spec"]["image"], "redis:7");
    assert_eq!(body["data"]["spec"]["ports"], json!(["6380:6379"]));
    let stored = db::projects::get_process_definition(
        &s.db.lock().unwrap(),
        body["data"]["project_id"].as_i64().unwrap(),
        "cache",
    )
    .unwrap()
    .unwrap();
    assert_eq!(stored.spec["environment"]["REDIS_PASSWORD"], "s3cret");
    assert_eq!(
        call(&s, Method::GET, &format!("{base}/redis"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );

    for bad in [
        json!({"name": "cache", "environments": ["production"], "spec": {"environment": {"NEW": "[REDACTED]"}}}),
        json!({"name": "cache", "environments": ["production"], "spec": {"image": "[REDACTED]"}}),
        json!({"name": "cache", "environments": ["production"]}),
    ] {
        let (status, body) =
            call(&s, Method::PUT, &format!("{base}/cache"), Some(bad.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }

    let (status, body) = call(&s, Method::DELETE, &format!("{base}/cache"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["name"], "cache");
    assert_eq!(
        call(&s, Method::GET, &format!("{base}/cache"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn process_definition_bodies_are_checked() {
    let s = state().await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/process-definitions");
    let cases = [
        json!({"name": "Web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": [], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["production", "production"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["staging"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"], "extra": 1}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"]}, "extra": 1}),
        json!({"name": "web", "environments": ["production"]}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "docker", "image": "r", "command": ["x"], "volumes": [{"source": "a", "target": "/b", "mode": "rw"}]}}),
    ];
    for body in cases {
        let (status, res) = call(&s, Method::POST, &base, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let (status, _) = call(
        &s,
        Method::POST,
        &format!("{P}/nope/process-definitions"),
        Some(docker_def()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_keys_are_refused() {
    use tower::ServiceExt;
    let s = state().await;
    create(&s, laravel("orbit")).await;
    let body = r#"{"name":"web","environments":["production"],"spec":{"runtime":"docker","image":"r","command":["x"],"environment":{"A":"1","A":"2"}}}"#;
    let req = axum::http::Request::builder()
        .method(Method::POST)
        .uri(format!("{P}/orbit/process-definitions"))
        .header("authorization", "Bearer t")
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body))
        .unwrap();
    let res = crate::api::router(s).oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}
