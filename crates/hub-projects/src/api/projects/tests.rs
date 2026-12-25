//! Project and project process handler tests against an in-memory database.

use laravel::Application;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use super::refuse_with_instances;
use crate::api::tests::{TestState, call, state};
use crate::db;

const P: &str = "/api/v1/projects";

fn laravel(slug: &str) -> Value {
    json!({
        "slug": slug,
        "type": "laravel-app",
        "repository_url": format!("https://github.com/acme/{slug}.git"),
        "root": "public",
    })
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, P, Some(body)).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

#[laravel::test(app = crate::app::testing)]
async fn create_records_the_project_and_retries_answer_200(app: Application) {
    let s = state(&app).await;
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
    assert_eq!(p["mail"], "mailpit");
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

#[laravel::test(app = crate::app::testing)]
async fn project_mail_policy_round_trips_and_rejects_invalid_values(app: Application) {
    let s = state(&app).await;
    let mut body = laravel("orbit");
    body["mail"] = json!("project");
    let (status, response) = create(&s, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    assert_eq!(response["data"]["mail"], "project");
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::OK);
    let (status, response) = patch(&s, "orbit", json!({"mail": "mailpit"})).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["data"]["mail"], "mailpit");
    assert_eq!(create(&s, body).await.0, StatusCode::CONFLICT);
    let (status, response) = patch(&s, "orbit", json!({"mail": null})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
    assert_eq!(code(&response), "validation.failed");
}

#[laravel::test(app = crate::app::testing)]
async fn project_runtime_minors_default_validate_and_clear(app: Application) {
    let s = state(&app).await;
    let bun = orbit_proto::runtimes::bun().default;
    // A Project runs the default PHP minor and no Bun unless it names others.
    let (status, created) = create(&s, laravel("orbit")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["php_version"], "8.5");
    assert_eq!(created["data"]["bun_version"], Value::Null);
    // A retry that omits the minors matches whatever is stored.
    let (status, _) = patch(&s, "orbit", json!({"bun_version": bun})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::OK);

    // Minors that Core YAML does not pin are refused per field.
    let mut unpinned = laravel("shop");
    unpinned["php_version"] = json!("7.4");
    unpinned["bun_version"] = json!("0.1");
    let (status, refused) = create(&s, unpinned).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert_eq!(code(&refused), "validation.failed");
    for field in ["php_version", "bun_version"] {
        assert!(refused["error"]["details"][field].is_array(), "{refused}");
    }
    let (status, refused) = patch(&s, "orbit", json!({"php_version": 8.5})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

    // `null` means the Project needs no PHP; show reads back what update stored.
    let mut js = laravel("site");
    js["type"] = json!("node-package");
    js["php_version"] = json!(null);
    js["bun_version"] = json!(bun);
    let (status, created) = create(&s, js).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["php_version"], Value::Null);
    assert_eq!(created["data"]["bun_version"], bun);
    let (status, updated) = patch(
        &s,
        "site",
        json!({"php_version": "8.5", "bun_version": null}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    let (_, shown) = call(&s, Method::GET, &format!("{P}/site"), None).await;
    assert_eq!(shown["data"]["php_version"], "8.5");
    assert_eq!(shown["data"]["bun_version"], Value::Null);
}

#[laravel::test(app = crate::app::testing)]
async fn create_refuses_conflicts(app: Application) {
    let s = state(&app).await;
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

#[laravel::test(app = crate::app::testing)]
async fn create_validates_fields(app: Application) {
    let s = state(&app).await;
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
        assert_eq!(code(&res), "validation.failed");
    }
    // A package may use the repository root.
    let mut package = laravel("pkg");
    package["type"] = json!("node-package");
    package["root"] = json!(".");
    assert_eq!(create(&s, package).await.0, StatusCode::CREATED);
}

#[laravel::test(app = crate::app::testing)]
async fn generic_project_names_one_known_node(app: Application) {
    let s = state(&app).await;
    let (status, body) = create(&s, json!({"slug": "box", "type": "generic", "node": "n1"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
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

#[laravel::test(app = crate::app::testing)]
async fn list_pages_by_name(app: Application) {
    let s = state(&app).await;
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

#[laravel::test(app = crate::app::testing)]
async fn show_finds_by_slug(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let (status, body) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["slug"], "orbit");
    let (status, body) = call(&s, Method::GET, &format!("{P}/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "not_found");
}

#[laravel::test(app = crate::app::testing)]
async fn update_changes_fields_and_keeps_rules(app: Application) {
    let s = state(&app).await;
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

#[laravel::test(app = crate::app::testing)]
async fn instructions_are_created_shown_listed_updated_and_cleared(app: Application) {
    let s = state(&app).await;
    let text = "# Orbit\n\nRun `cargo test` before you push.\n";
    let mut body = laravel("orbit");
    body["instructions"] = json!(text);
    let (status, created) = create(&s, body.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["instructions"], text);

    // A retry that leaves them out still matches; one with other text is another identity.
    assert_eq!(create(&s, laravel("orbit")).await.0, StatusCode::OK);
    body["instructions"] = json!("other");
    let (status, refused) = create(&s, body).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&refused), "project.identity_conflict");

    let (_, shown) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(shown["data"]["instructions"], text);
    let (_, listed) = call(&s, Method::GET, P, None).await;
    assert_eq!(listed["data"][0]["instructions"], text);

    let patch = |body: Value| {
        let s = s.clone();
        async move { call(&s, Method::PATCH, &format!("{P}/orbit"), Some(body)).await }
    };
    // Instructions alone are an update, and they may change with source fields or the code.
    let (status, updated) = patch(json!({"instructions": "Use `just check`."})).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["instructions"], "Use `just check`.");
    let (status, updated) = patch(json!({"instructions": "Two.", "code": "ORX"})).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["instructions"], "Two.");

    // Leaving them out keeps them; null clears them.
    let (_, updated) = patch(json!({"name": "Orbit"})).await;
    assert_eq!(updated["data"]["instructions"], "Two.");
    let (status, updated) = patch(json!({"instructions": null})).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["instructions"], Value::Null);
    let (_, shown) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(shown["data"]["instructions"], Value::Null);
    // None of these updates named the icon, so it and its revision stay as created.
    assert_eq!(shown["data"]["icon"], Value::Null);
    assert_eq!(shown["data"]["icon_revision"], 0);

    // A generic Project takes them too, and null on create means none.
    let (status, generic) = create(
        &s,
        json!({"slug": "box", "type": "generic", "instructions": null}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{generic}");
    assert_eq!(generic["data"]["instructions"], Value::Null);
    let (status, generic) = call(
        &s,
        Method::PATCH,
        &format!("{P}/box"),
        Some(json!({"instructions": "Generic."})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{generic}");
    assert_eq!(generic["data"]["instructions"], "Generic.");
}

#[laravel::test(app = crate::app::testing)]
async fn instructions_are_validated(app: Application) {
    let s = state(&app).await;
    let limit = super::rules::INSTRUCTIONS_MAX_BYTES;
    for bad in [
        json!(""),
        json!("a".repeat(limit + 1)),
        json!("bell\u{7}"),
        json!(42),
        json!(["a"]),
    ] {
        let mut body = laravel("orbit");
        body["instructions"] = bad.clone();
        let (status, refused) = create(&s, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {refused}");
        assert_eq!(code(&refused), "validation.failed");
        assert!(
            refused["error"]["details"]["instructions"].is_array(),
            "{refused}"
        );
    }
    let mut body = laravel("orbit");
    body["instructions"] = json!("a".repeat(limit));
    assert_eq!(create(&s, body).await.0, StatusCode::CREATED);

    let (status, refused) = call(
        &s,
        Method::PATCH,
        &format!("{P}/orbit"),
        Some(json!({"instructions": "a".repeat(limit + 1)})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    let (_, shown) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(shown["data"]["instructions"], json!("a".repeat(limit)));
}

#[laravel::test(app = crate::app::testing)]
async fn generic_update_takes_no_repository_fields(app: Application) {
    let s = state(&app).await;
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

#[laravel::test(app = crate::app::testing)]
async fn destroy_removes_the_project_and_its_processes(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let queue = json!({"name": "queue", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/usr/bin/php", "artisan", "queue:work"]}});
    let (status, _) = call(
        &s,
        Method::POST,
        &format!("{P}/orbit/processes"),
        Some(queue),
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
    // A new Project with the same slug starts without the old project processes.
    create(&s, laravel("orbit")).await;
    let (_, body) = call(&s, Method::GET, &format!("{P}/orbit/processes"), None).await;
    assert_eq!(body["data"], json!([]));
}

#[test]
fn destroy_refuses_a_project_with_instances() {
    let err = refuse_with_instances("orbit", 1).unwrap_err();
    assert!(format!("{err:?}").contains("project.has_instances"));
    assert!(refuse_with_instances("orbit", 0).is_ok());
}

// ---- project processes ----

fn docker_process() -> Value {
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

#[laravel::test(app = crate::app::testing)]
async fn project_processes_round_trip_with_redacted_environment(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/processes");

    let (status, body) = call(&s, Method::POST, &base, Some(docker_process())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let d = &body["data"];
    assert_eq!(d["name"], "redis");
    let id = d["id"].as_str().unwrap().to_owned();
    assert!(d["project_id"].is_i64());
    assert_eq!(d["spec"]["environment"]["REDIS_PASSWORD"], "[REDACTED]");
    assert_eq!(d["spec"]["volumes"][0]["read_only"], false);
    assert!(!body.to_string().contains("s3cret"));
    let raw: String = db::sql("SELECT spec FROM project_processes")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw.contains("s3cret"), "the stored spec is encrypted");

    let (status, body) = call(&s, Method::POST, &base, Some(docker_process())).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::CONFLICT, "project_process.name_taken")
    );

    let (_, body) = call(&s, Method::GET, &base, None).await;
    assert_eq!(body["data"][0]["name"], "redis");
    // Show, update and destroy take the id the list answers, not the name.
    assert_eq!(body["data"][0]["id"], id.as_str());
    let at = format!("{base}/{id}");
    assert_eq!(
        call(&s, Method::GET, &format!("{base}/redis"), None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert!(body["data"][0]["spec"].get("command").is_none());
    assert_eq!(body["meta"]["next_cursor"], Value::Null);

    let (status, body) = call(&s, Method::GET, &at, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["spec"]["command"], json!(["redis-server"]));

    // An update sends [REDACTED] to keep a secret and changes only the members it sends.
    let update = json!({"name": "cache", "environments": ["production"], "spec": {
        "environment": {"REDIS_PASSWORD": "[REDACTED]", "EXTRA": "1"}, "ports": ["6380:6379"]}});
    let (status, body) = call(&s, Method::PUT, &at, Some(update)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "cache");
    assert_eq!(body["data"]["spec"]["image"], "redis:7");
    assert_eq!(body["data"]["spec"]["ports"], json!(["6380:6379"]));
    let stored =
        db::projects::get_project_process(body["data"]["project_id"].as_i64().unwrap(), "cache")
            .await
            .unwrap()
            .unwrap();
    assert_eq!(stored.spec["environment"]["REDIS_PASSWORD"], "s3cret");
    assert_eq!(stored.id, id, "a rename keeps the id");

    for bad in [
        json!({"name": "cache", "environments": ["production"], "spec": {"environment": {"NEW": "[REDACTED]"}}}),
        json!({"name": "cache", "environments": ["production"], "spec": {"image": "[REDACTED]"}}),
        json!({"name": "cache", "environments": ["production"]}),
    ] {
        let (status, body) = call(&s, Method::PUT, &at, Some(bad.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }

    let (status, body) = call(&s, Method::DELETE, &at, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["name"], "cache");
    assert_eq!(
        call(&s, Method::GET, &at, None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[laravel::test(app = crate::app::testing)]
async fn project_process_create_rejects_redacted_secrets(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/processes");
    let mut process = docker_process();
    process["spec"]["environment"]["REDIS_PASSWORD"] = json!("[REDACTED]");

    let (status, body) = call(&s, Method::POST, &base, Some(process)).await;
    assert_eq!(
        (status, code(&body)),
        (StatusCode::UNPROCESSABLE_ENTITY, "validation.failed")
    );
    let (_, body) = call(&s, Method::GET, &base, None).await;
    assert_eq!(body["data"], json!([]));
}

#[laravel::test(app = crate::app::testing)]
async fn project_process_update_promotes_systemd_template_in_place(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/processes");
    let dev = json!({"name": "worker", "environments": ["development"], "spec": {
        "runtime": "systemd", "command": ["/bin/worker"],
        "environment": {"MODE": "dev"}, "required_mount_paths": ["/mnt/data"]
    }});
    let (status, body) = call(&s, Method::POST, &base, Some(dev)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["data"]["id"].as_str().unwrap();
    let at = format!("{base}/{id}");

    let prod = json!({"name": "worker", "environments": ["production"], "spec": {
        "environment": null, "required_mount_paths": null
    }});
    let (status, body) = call(&s, Method::PUT, &at, Some(prod)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["id"], id);
    assert_eq!(body["data"]["environments"], json!(["production"]));
    assert_eq!(
        body["data"]["spec"],
        json!({"runtime": "systemd", "command": ["/bin/worker"]})
    );
    let (_, persisted) = call(&s, Method::GET, &at, None).await;
    assert_eq!(persisted["data"], body["data"]);
}

#[laravel::test(app = crate::app::testing)]
async fn project_process_bodies_are_checked(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let base = format!("{P}/orbit/processes");
    let cases = [
        json!({"name": "Web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": [], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["production", "production"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["staging"], "spec": {"runtime": "systemd", "command": ["/x"]}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"], "extra": 1}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"]}, "extra": 1}),
        json!({"name": "web", "environments": ["production"]}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "docker", "image": "r", "command": ["x"], "volumes": [{"source": "a", "target": "/b", "mode": "rw"}]}}),
        // Paths the agent would refuse at instance:create: a trailing slash, `//` and `.`.
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"], "working_directory": "/srv/workspace/apps/web/"}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"], "working_directory": "/srv//workspace"}}),
        json!({"name": "web", "environments": ["production"], "spec": {"runtime": "systemd", "command": ["/x"], "environment_file": "/srv/workspace/./.env"}}),
    ];
    for body in cases {
        let (status, res) = call(&s, Method::POST, &base, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
    }
    let (status, _) = call(
        &s,
        Method::POST,
        &format!("{P}/nope/processes"),
        Some(docker_process()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[laravel::test(app = crate::app::testing)]
async fn duplicate_keys_are_refused(app: Application) {
    use crate::api::tests::GatewayRequests;
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let body = r#"{"name":"web","environments":["production"],"spec":{"runtime":"docker","image":"r","command":["x"],"environment":{"A":"1","A":"2"}}}"#;
    let res = s
        .app
        .post(format!("{P}/orbit/processes"))
        .header("content-type", "application/json")
        .body(body)
        .await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[laravel::test(app = crate::app::testing)]
async fn github_ssh_origins_are_stored_as_https_and_others_refused(app: Application) {
    let s = state(&app).await;
    let mut ssh = laravel("orbit");
    ssh["repository_url"] = json!("git@github.com:acme/orbit.git");
    let (status, body) = create(&s, ssh.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(
        body["data"]["repository_url"],
        "https://github.com/acme/orbit.git"
    );
    // A retry with the SSH spelling is the same Project.
    assert_eq!(create(&s, ssh).await.0, StatusCode::OK);

    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("{P}/orbit"),
        Some(json!({"repository_url": "ssh://git@github.com/acme/orbit"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["repository_url"],
        "https://github.com/acme/orbit"
    );

    for url in [
        "git@gitlab.com:acme/app.git",
        "ssh://git@gitlab.com/acme/app",
    ] {
        let mut other = laravel("other");
        other["repository_url"] = json!(url);
        let (status, body) = create(&s, other).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
        let (status, body) = call(
            &s,
            Method::PATCH,
            &format!("{P}/orbit"),
            Some(json!({"repository_url": url})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{url}: {body}");
    }
}

/// Records an active Instance `name` of Project `slug` on node `dev`, with its own `root` when
/// given, a Route when `routed`, and as production when `production`. Answers its id.
async fn held(slug: &str, name: &str, root: Option<&str>, routed: bool, production: bool) -> i64 {
    use crate::db::{instances as idb, routes as rdb};
    if db::get_node("dev").await.unwrap().is_none() {
        db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
    let p = crate::db::projects::get_project(slug)
        .await
        .unwrap()
        .unwrap();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p.id,
            node: "dev".into(),
            worker_node: None,
            name: name.into(),
            branch: Some("main".into()),
            root: root.map(str::to_owned),
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, Utc::now())
        .await
        .unwrap();
    if production {
        idb::set_production(i.id, i.id, "main", "abc1234", Utc::now())
            .await
            .unwrap();
    }
    if routed {
        rdb::insert(
            &rdb::NewRoute {
                domain: format!("{name}.{slug}.test"),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(i.id),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
    }
    i.id
}

async fn patch(s: &TestState, slug: &str, body: Value) -> (StatusCode, Value) {
    call(s, Method::PATCH, &format!("{P}/{slug}"), Some(body)).await
}

#[laravel::test(app = crate::app::testing)]
async fn update_refuses_changes_running_instances_cannot_follow(app: Application) {
    let s = state(&app).await;
    let mut shop = laravel("shop");
    shop["default_branch"] = json!("main");
    create(&s, shop).await;
    held("shop", "prod", None, true, true).await;

    let refused = [
        // The routed production Instance inherits the root, so it needs a web root.
        (
            json!({"type": "laravel-package", "root": "."}),
            "route.target_web_root_unsupported",
        ),
        (json!({"root": "apps/web/public"}), "project.root_in_use"),
        (json!({"type": "symfony-app"}), "project.type_in_use"),
        (
            json!({"repository_url": "https://github.com/acme/elsewhere"}),
            "project.production_repository_mismatch",
        ),
        (json!({"slug": "store"}), "project.slug_projection_failed"),
    ];
    for (body, expected) in refused {
        let (status, res) = patch(&s, "shop", body.clone()).await;
        assert_eq!(
            (status, code(&res)),
            (StatusCode::CONFLICT, expected),
            "{body}: {res}"
        );
    }
    let (_, res) = patch(
        &s,
        "shop",
        json!({"repository_url": "https://github.com/acme/elsewhere"}),
    )
    .await;
    assert!(res["error"]["details"]["instance_id"].is_string(), "{res}");

    // Nothing was recorded.
    let (_, shown) = call(&s, Method::GET, &format!("{P}/shop"), None).await;
    assert_eq!(shown["data"]["type"], "laravel-app");
    assert_eq!(shown["data"]["root"], "public");

    // What reaches no Instance still changes: the name, another URL for the same repository, a
    // type that runs the same, and the default branch while no default Instance follows it.
    for body in [
        json!({"name": "Shop"}),
        json!({"repository_url": "git@github.com:acme/shop"}),
        json!({"default_branch": "develop"}),
        json!({"root": "public"}),
    ] {
        let (status, res) = patch(&s, "shop", body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}: {res}");
    }

    // The default development Instance follows the default branch.
    held("shop", "default", Some("public"), true, false).await;
    let (status, res) = patch(&s, "shop", json!({"default_branch": "main"})).await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "project.source_switch_failed"),
        "{res}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn update_checks_development_instances(app: Application) {
    let s = state(&app).await;
    let mut site = laravel("site");
    site["type"] = json!("monorepo");
    site["root"] = json!("apps/web/public");
    create(&s, site).await;
    let unrouted = held("site", "feature", Some("public"), false, false).await;

    // A web type needs a Route on every active Instance.
    let (status, res) = patch(&s, "site", json!({"type": "symfony-app"})).await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "project.type_requires_route"),
        "{res}"
    );
    assert_eq!(
        res["error"]["details"]["instance_ids"],
        unrouted.to_string()
    );

    // An Instance with its own root does not hold the Project's root.
    let (status, res) = patch(&s, "site", json!({"root": "apps/site/public"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");

    let (status, res) = patch(
        &s,
        "site",
        json!({"repository_url": "https://github.com/acme/other-site"}),
    )
    .await;
    assert_eq!(
        (status, code(&res)),
        (StatusCode::CONFLICT, "project.repository_preflight_failed"),
        "{res}"
    );
}

/// A monorepo whose Instances that inherit its root are neither routed nor production may change
/// its root to the checkout root `.`, and only to it; a routed or production one still holds it,
/// and another type still holds it and refuses `.`.
#[laravel::test(app = crate::app::testing)]
async fn update_moves_an_unrouted_monorepo_root(app: Application) {
    let s = state(&app).await;
    let monorepo = |slug: &str| {
        let mut body = laravel(slug);
        body["type"] = json!("monorepo");
        body["root"] = json!("apps/hud/public");
        body
    };
    let refused = |status: StatusCode, res: &Value, expected: &str, body: &Value| {
        assert_eq!(
            (status, code(res)),
            (StatusCode::CONFLICT, expected),
            "{body}: {res}"
        );
    };

    // A new monorepo may start at the checkout root.
    let mut root = monorepo("tree");
    root["root"] = json!(".");
    let (status, res) = create(&s, root).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    assert_eq!(res["data"]["root"], ".");

    // Two web roots: an unrouted Instance that inherits the root holds it, since FrankenPHP would have to follow.
    let mut apps = monorepo("apps");
    apps["root"] = json!("apps/a/public");
    create(&s, apps).await;
    held("apps", "default", None, false, false).await;
    let body = json!({"root": "apps/b/public"});
    let (status, res) = patch(&s, "apps", body.clone()).await;
    refused(status, &res, "project.root_in_use", &body);

    // A stale web root may become the checkout root, and stays there while the Instance inherits it.
    create(&s, monorepo("orbit")).await;
    held("orbit", "default", None, false, false).await;
    let (status, res) = patch(&s, "orbit", json!({"root": "."})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["root"], ".");
    let body = json!({"root": "apps/web/public"});
    let (status, res) = patch(&s, "orbit", body.clone()).await;
    refused(status, &res, "project.root_in_use", &body);

    // A production Instance that inherits the root holds it, also for `.`.
    create(&s, monorepo("prod")).await;
    held("prod", "prod", None, false, true).await;
    for body in [json!({"root": "."}), json!({"root": "apps/web/public"})] {
        let (status, res) = patch(&s, "prod", body.clone()).await;
        refused(status, &res, "project.root_in_use", &body);
    }

    // A routed Instance that inherits the root holds it, and needs a web root.
    create(&s, monorepo("site")).await;
    held("site", "default", None, true, false).await;
    let body = json!({"root": "."});
    let (status, res) = patch(&s, "site", body.clone()).await;
    refused(status, &res, "route.target_web_root_unsupported", &body);
    let body = json!({"root": "apps/web/public"});
    let (status, res) = patch(&s, "site", body.clone()).await;
    refused(status, &res, "project.root_in_use", &body);

    // Another type keeps its rules, unrouted too.
    create(&s, laravel("shop")).await;
    held("shop", "default", None, false, false).await;
    let body = json!({"root": "apps/web/public"});
    let (status, res) = patch(&s, "shop", body.clone()).await;
    refused(status, &res, "project.root_in_use", &body);
    let (status, res) = patch(&s, "shop", json!({"root": "."})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
}

/// `nested_fleet` is set, shown, changed and cleared beside plain Instances, which stay plain; it is validated member by
/// member; clearing it is refused while a nested Instance needs it.
#[laravel::test(app = crate::app::testing)]
async fn nested_fleet_is_set_validated_and_held_by_nested_instances(app: Application) {
    let s = state(&app).await;
    create(&s, laravel("orbit")).await;
    let plain = held("orbit", "default", None, false, false).await;
    let (status, body) = call(&s, Method::GET, &format!("{P}/orbit"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["nested_fleet"], Value::Null);

    let fleet = json!({
        "api": "http://10.232.2.11:8080",
        "nodes": ["app-dev", "app-prod"],
        "inner_size": "64GiB",
        "memory": "32GiB",
    });
    let (status, body) = patch(&s, "orbit", json!({"nested_fleet": fleet})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["nested_fleet"]["nodes"], fleet["nodes"]);
    assert_eq!(body["data"]["nested_fleet"]["hub"], "gateway");
    assert_eq!(
        db::nested_fleets::instance(plain).await.unwrap(),
        None,
        "the plain default stays plain"
    );

    for bad in [
        json!({"api": "http://10.232.2.11:8080", "nodes": []}),
        json!({"api": "http://10.232.2.11:8080", "nodes": ["a"], "checks": []}),
        json!({"api": "http://example.com:8080", "nodes": ["a"]}),
        json!(["gateway"]),
    ] {
        let (status, body) = patch(&s, "orbit", json!({"nested_fleet": bad})).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(code(&body), "validation.failed");
    }

    let nested = held("orbit", "orbit-default", None, false, false).await;
    db::nested_fleets::mark(nested, true).await.unwrap();
    let (status, body) = patch(&s, "orbit", json!({"nested_fleet": null})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "project.nested_fleet_in_use");
    let changed =
        json!({"api": "http://10.232.2.11:8080", "hub": "inner-hub", "nodes": ["app-dev"]});
    let (status, body) = patch(&s, "orbit", json!({"nested_fleet": changed})).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a change applies at the next fleet phase"
    );
    assert_eq!(body["data"]["nested_fleet"], changed);
}
