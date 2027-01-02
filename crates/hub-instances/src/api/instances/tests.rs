//! Instance and setup step handler tests against an in-memory database. NATS is not running, so the create and
//! destroy Operations fail at the node; the local run covers the agent paths.

use crate::api::tests::HubRequests;
use laravel::Application;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use serde_json::{Value, json};

use super::{base64, resolve_name};
use crate::api::tests::{TestState, call, state};
use crate::db;
use crate::db::instances::{self as idb, status};

const I: &str = "/api/v1/instances";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

pub(super) async fn project(s: &TestState, slug: &str, kind: &str) {
    let body = if kind == "generic" {
        json!({"slug": slug, "type": "generic"})
    } else {
        json!({"slug": slug, "type": kind, "repository_url": format!("https://github.com/acme/{slug}.git"),
               "root": "public", "default_branch": "main"})
    };
    let (status, res) = call(s, Method::POST, "/api/v1/projects", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
}

/// A node with an active app-dev role (and one without).
async fn nodes() {
    db::insert_node("dev", "10.44.0.5", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    db::insert_node("db", "10.44.0.6", &["database".into()], Utc::now())
        .await
        .unwrap();
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, I, Some(body)).await
}

/// Records Project `slug` of `kind` with an Instance on `node` in `status`, as a finished create leaves it, with the
/// container address 10.253.0.20. Answers its id.
pub async fn instance_on(node: &str, slug: &str, kind: &str, status: &str) -> i64 {
    let f = crate::db::projects::ProjectFields {
        name: slug.into(),
        slug: slug.into(),
        code: slug.to_uppercase()[..3].into(),
        kind: kind.into(),
        repository_url: Some(format!("https://github.com/a/{slug}")),
        repository_identity: Some(format!("github.com/a/{slug}")),
        source_access: "github_app".into(),
        default_branch: Some("main".into()),
        root: Some("public".into()),
        node: None,
        instructions: None,
        mail: orbit_proto::DevelopmentMail::default(),
        php_version: Some("8.5".into()),
        bun_version: None,
    };
    let p = crate::db::projects::insert_project(&f, Utc::now())
        .await
        .unwrap();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p.id,
            node: node.into(),
            worker_node: None,
            name: "default".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("k"))]),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_container(
        i.id,
        "instance-1",
        "10.253.0.20",
        "main",
        "abc1234",
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(i.id, status, Utc::now()).await.unwrap();
    i.id
}

/// Waits for the Operation's job to end (it fails: no node answers).
pub async fn settle(s: &TestState, op: &Value) {
    let id = op["id"].as_str().unwrap();
    for _ in 0..100 {
        let (_, body) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if body["data"]["poll_after_seconds"].is_null() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("operation {id} did not end");
}

#[laravel::test(app = crate::app::testing)]
async fn instance_runtime_overrides_validate_and_show_the_effective_minors(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    let bun = orbit_proto::runtimes::bun().default;
    // Unpinned minors are refused before anything is recorded.
    let (status, refused) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "main", "php_version": "7.4", "bun_version": "9.9"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    for field in ["php_version", "bun_version"] {
        assert!(refused["error"]["details"][field].is_array(), "{refused}");
    }
    // A create records the override; the Instance runs it over its Project's minors.
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "main", "bun_version": bun}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;
    let (_, shown) = call(&s, Method::GET, &format!("{I}/{id}"), None).await;
    let i = &shown["data"];
    assert_eq!(i["php_version"], Value::Null);
    assert_eq!(i["bun_version"], bun);
    assert_eq!(i["runtime"], json!({"php": "8.5", "bun": bun}));
    // The node serves the Instance's minors.
    let served = idb::node_runtimes("dev").await.unwrap();
    assert!(served.bun.contains(bun));

    // An update clears the Bun override and refuses an unpinned PHP minor.
    let path = format!("{I}/{id}");
    let (status, refused) = call(
        &s,
        Method::PATCH,
        &path,
        Some(json!({"php_version": "5.6"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
    assert!(
        refused["error"]["details"]["php_version"].is_array(),
        "{refused}"
    );
    let (status, updated) =
        call(&s, Method::PATCH, &path, Some(json!({"bun_version": null}))).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["bun_version"], Value::Null);
    assert_eq!(
        updated["data"]["runtime"],
        json!({"php": "8.5", "bun": null})
    );
    assert!(idb::node_runtimes("dev").await.unwrap().bun.is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn create_admits_the_default_and_keeps_its_env_secret(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    // The Project's default branch name names the default.
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "main", "domain": "shop.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.create");
    assert_eq!(body["data"]["node"], "dev");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;

    let i = idb::get(id).await.unwrap().unwrap();
    assert_eq!(i.name, "default");
    assert_eq!(i.branch.as_deref(), Some("main"));
    assert_eq!(i.environment["APP_URL"], "https://shop.orbit");
    assert_eq!(i.environment["APP_ENV"], "development");
    let key = i.environment["APP_KEY"].as_str().unwrap();
    assert!(key.starts_with("base64:") && key.len() == 51, "{key}");
    crate::api::tests::assert_operations_hold_none_of(&[key]).await;
    // No node answered, so the create failed and the Instance is failed.
    assert_eq!(i.status, status::FAILED);

    let (status, shown) = call(&s, Method::GET, &format!("{I}/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    let v = &shown["data"];
    assert_eq!(v["project"], "shop");
    assert_eq!(v["default"], true);
    assert_eq!(v["url"], "https://shop.orbit");
    assert_eq!(v["effective_root"], "public");
    assert_eq!(v["web_port"], 8080);
    // Its Conn Server's port was reserved with it; the environment id comes once the create ran the server.
    assert_eq!(
        v["conn"],
        json!({"environment_id": null, "url": "http://10.44.0.5:3800"})
    );
    assert!(!shown.to_string().contains(key));

    let (_, listed) = call(&s, Method::GET, &format!("{I}?project=shop"), None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert_eq!(listed["data"][0]["conn"]["url"], "http://10.44.0.5:3800");
    assert!(!listed.to_string().contains(key));

    let (status, again) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&again), "instance.placement_conflict");
}

/// Orbit's `CreateRouteAction::ensureForInstance` on every retry: a failed create whose Route was destroyed gets its
/// Route again when retried, so it never ends active with a domain and `APP_URL` but no Route. When another Route now
/// holds the domain, the retry is `409 route.domain_conflict` and changes nothing.
#[laravel::test(app = crate::app::testing)]
async fn create_retry_records_the_route_again_after_it_was_destroyed(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    let req = json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"});
    let (status, first) = create(&s, req.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let id = first["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &first["data"]).await;
    assert_eq!(idb::get(id).await.unwrap().unwrap().status, status::FAILED);
    let failed = crate::db::routes::for_instance(id).await.unwrap();
    assert_eq!(failed[0].status, "failed");
    crate::db::routes::delete(failed[0].id).await.unwrap();

    // Another Route took the domain: the retry is refused and the Instance stays failed, without a Route.
    let other = crate::db::routes::insert(
        &crate::db::routes::NewRoute {
            domain: "shop.orbit".into(),
            publication: "private".into(),
            node: "dev".into(),
            instance_id: None,
            web_root: Some("/srv/www".into()),
            upstream: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let (status, refused) = create(&s, req.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(code(&refused), "route.domain_conflict");
    assert_eq!(idb::get(id).await.unwrap().unwrap().status, status::FAILED);
    assert!(
        crate::db::routes::for_instance(id)
            .await
            .unwrap()
            .is_empty()
    );
    crate::db::routes::delete(other).await.unwrap();

    // The domain is free again: the retry records the Instance's Route as pending.
    let (status, retried) = create(&s, req).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    assert_eq!(retried["data"]["input"]["instance_id"].as_i64(), Some(id));
    let routes = crate::db::routes::for_instance(id).await.unwrap();
    assert_eq!(routes.len(), 1, "{routes:?}");
    assert_eq!(routes[0].domain, "shop.orbit");
    assert_eq!(routes[0].node, "dev");
    assert_eq!(routes[0].publication, "private");
    settle(&s, &retried["data"]).await;
}

/// Ported from `php:StartDevelopmentInstanceCreateAction::assertRetry`: retrying the same create returns the same
/// Instance/Operation (or retries a failed create on the same Instance) instead of failing with `instance.exists`;
/// differing placement is `instance.placement_conflict` and a removing Instance is `instance.removal_conflict`.
#[laravel::test(app = crate::app::testing)]
async fn create_retry_returns_same_instance_and_operation(app: Application) {
    let s = state(&app).await;
    nodes().await;
    db::insert_node("dev2", "10.44.0.6", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev2", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    project(&s, "shop", "laravel-app").await;

    let req = json!({"project": "shop", "node": "dev", "name": "main", "domain": "shop.orbit"});
    let (status, first) = create(&s, req.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{first}");
    let id = first["data"]["input"]["instance_id"].as_i64().unwrap();
    let first_op = first["data"]["id"].as_str().unwrap().to_owned();
    settle(&s, &first["data"]).await;
    assert_eq!(idb::get(id).await.unwrap().unwrap().status, status::FAILED);
    assert_eq!(
        crate::db::routes::for_instance(id).await.unwrap()[0].status,
        "failed"
    );

    // Same placement on a failed create retries the same Instance and resets its failed Route to pending.
    let (status, retried) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{retried}");
    assert_eq!(retried["data"]["input"]["instance_id"].as_i64(), Some(id));
    assert_ne!(retried["data"]["id"].as_str().unwrap(), first_op);
    settle(&s, &retried["data"]).await;

    // While a create is in flight (creating + running Operation), retrying returns that exact same Operation.
    let running = crate::operations::record(
        "dev",
        crate::operations::instances::CREATE,
        json!({"instance_id": id, "project": "shop", "name": "default"}),
    )
    .await
    .unwrap();
    idb::set_status(id, status::CREATING, Utc::now())
        .await
        .unwrap();
    let (status, replay) = create(&s, req.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay}");
    assert_eq!(replay["data"]["id"], running.id.to_string());
    assert_eq!(replay["data"]["input"]["instance_id"].as_i64(), Some(id));

    // Once active, retrying returns the same succeeded Operation and Instance.
    let mut done = running.clone();
    done.status = db::Status::Succeeded;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (status, replay_active) = create(&s, req.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{replay_active}");
    assert_eq!(replay_active["data"]["id"], running.id.to_string());
    assert_eq!(replay_active["data"]["status"], "succeeded");
    assert_eq!(
        replay_active["data"]["input"]["instance_id"].as_i64(),
        Some(id)
    );

    // Differing placement (node, branch, root, or domain) fails with instance.placement_conflict.
    for changed in [
        json!({"project": "shop", "node": "dev2", "name": "default", "domain": "shop.orbit"}),
        json!({"project": "shop", "node": "dev", "name": "default", "branch": "other", "domain": "shop.orbit"}),
        json!({"project": "shop", "node": "dev", "name": "default", "root": "app", "domain": "shop.orbit"}),
        json!({"project": "shop", "node": "dev", "name": "default", "domain": "other.orbit"}),
    ] {
        let (status, res) = create(&s, changed.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{changed}: {res}");
        assert_eq!(code(&res), "instance.placement_conflict", "{changed}");
    }

    // While destroying, retry fails with instance.removal_conflict.
    idb::set_status(id, status::DESTROYING, Utc::now())
        .await
        .unwrap();
    let (status, res) = create(&s, req).await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "instance.removal_conflict");
}

#[laravel::test(app = crate::app::testing)]
async fn create_refuses_what_orbit_refuses(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    project(&s, "notes", "generic").await;

    let (status, body) = create(
        &s,
        json!({"project": "nope", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "Bad_Name"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "x", "extra": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (_, body) = create(
        &s,
        json!({"project": "notes", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(code(&body), "project.repository_required");
    let (_, body) = create(
        &s,
        json!({"project": "shop", "node": "db", "name": "default"}),
    )
    .await;
    assert_eq!(code(&body), "instance.host_unavailable");
    let (_, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(code(&body), "instance.default_missing");

    // A default whose create has not seeded yet cannot be copied.
    let pid = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap()
        .id;
    let d = idb::insert(
        &idb::NewInstance {
            project_id: pid,
            node: "dev".into(),
            worker_node: None,
            name: "default".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::from_iter([("APP_KEY".into(), json!("base64:seed"))]),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (_, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(code(&body), "instance.default_seed_in_flight");

    {
        idb::set_seed(d.id, "seed-abc1234", "abc1234", Utc::now())
            .await
            .unwrap();
        idb::set_status(d.id, status::ACTIVE, Utc::now())
            .await
            .unwrap();
        db::insert_node("dev2", "h", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("dev2", "app-dev", "active", Utc::now())
            .await
            .unwrap();
    }
    let (_, body) = create(
        &s,
        json!({"project": "shop", "node": "dev2", "name": "feature"}),
    )
    .await;
    assert_eq!(code(&body), "instance.default_elsewhere");

    // A copy takes the default's APP_KEY and its own branch.
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    let c = idb::get(id).await.unwrap().unwrap();
    assert_eq!(c.environment["APP_KEY"], "base64:seed");
    assert_eq!(c.branch.as_deref(), Some("feature"));
    assert_eq!(c.source_instance_id, Some(d.id));

    // The default keeps its copies' seed: it cannot go first, and the busy copy cannot go either.
    let (_, body) = call(&s, Method::DELETE, &format!("{I}/{}", d.id), None).await;
    assert_eq!(code(&body), "instance.default_has_copies");
    // The copy's create may already have failed on the offline node, so a running Operation of
    // the copy holds it here.
    let held = crate::db::Operation {
        id: uuid::Uuid::new_v4(),
        node: "dev".into(),
        kind: "instance.create".into(),
        input: json!({"instance_id": id}),
        status: crate::db::Status::Running,
        result: None,
        error: None,
        error_code: None,
        created_at: chrono::Utc::now(),
        finished_at: None,
    };
    crate::db::insert_operation(&held).await.unwrap();
    let (_, body) = call(&s, Method::DELETE, &format!("{I}/{id}"), None).await;
    assert_eq!(code(&body), "operation.target_busy");

    // A Project with Instances cannot be destroyed.
    let (status, body) = call(&s, Method::DELETE, "/api/v1/projects/shop", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&body), "project.has_instances");
}

#[laravel::test(app = crate::app::testing)]
async fn destroy_of_a_failed_instance_starts_and_unknown_ids_are_404(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    let (_, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default"}),
    )
    .await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;
    let (status, body) = call(&s, Method::DELETE, &format!("{I}/{id}"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.destroy");
    settle(&s, &body["data"]).await;
    // The node is offline, so the record stays, failed.
    assert_eq!(idb::get(id).await.unwrap().unwrap().status, status::FAILED);
    assert_eq!(
        call(&s, Method::DELETE, &format!("{I}/999"), None).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        call(&s, Method::GET, &format!("{I}/x"), None).await.0,
        StatusCode::NOT_FOUND
    );
}

#[laravel::test(app = crate::app::testing)]
async fn setup_steps_are_ordered_named_and_bounded(app: Application) {
    let s = state(&app).await;
    project(&s, "shop", "laravel-app").await;
    let url = "/api/v1/projects/shop/setup-steps";
    let (status, body) = call(
        &s,
        Method::POST,
        url,
        Some(json!({"name": "migrate", "command": "php artisan migrate"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({"name": "migrate", "command": "php artisan migrate", "timeout_seconds": 240, "inputs": []})
    );
    let (status, _) = call(&s, Method::POST, url,
        Some(json!({"name": "composer", "command": "composer install", "timeout_seconds": 200, "before": "migrate"}))).await;
    assert_eq!(status, StatusCode::OK);
    // A step runs up to 900 s and a list up to 3,600 s, as every step list: past the old 540 s total is fine.
    let (status, body) = call(
        &s,
        Method::POST,
        url,
        Some(json!({"name": "seed", "command": "x", "timeout_seconds": 900})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = call(
        &s,
        Method::PATCH,
        &format!("{url}/seed"),
        Some(json!({"timeout_seconds": 901})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // 240 + 200 + 900 + 3 × 600 + 661 > 3,600 refuses; `rebalance` is no field.
    for n in ["a", "b", "c"] {
        let (status, body) = call(
            &s,
            Method::POST,
            url,
            Some(json!({"name": format!("long-{n}"), "command": "x", "timeout_seconds": 600})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = call(
        &s,
        Method::POST,
        url,
        Some(json!({"name": "past", "command": "x", "timeout_seconds": 661})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = call(
        &s,
        Method::PATCH,
        &format!("{url}/seed"),
        Some(json!({"timeout_seconds": 100, "rebalance": [{"name": "migrate", "timeout_seconds": 100}]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    for n in ["a", "b", "c"] {
        let (status, _) = call(&s, Method::DELETE, &format!("{url}/long-{n}"), None).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (_, listed) = call(&s, Method::GET, url, None).await;
    let names: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["composer", "migrate", "seed"]);
    // The list shows each command as Orbit does; the database file holds none of them.
    assert_eq!(listed["data"][1]["command"], "php artisan migrate");
    for r in crate::db::sql("SELECT command FROM project_setup_steps")
        .unwrap()
        .select()
        .await
        .unwrap()
    {
        let raw: String = r.try_get(0).unwrap();
        assert!(!raw.contains("artisan") && !raw.contains("composer") && raw != "x");
    }

    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("{url}/seed"),
        Some(json!({"after": "composer"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"][1]["name"], "seed");
    let (status, body) = call(
        &s,
        Method::PATCH,
        &format!("{url}/nope"),
        Some(json!({"command": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&body), "setup_step.not_found");
    let (status, body) = call(&s, Method::DELETE, &format!("{url}/seed"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["name"], "seed");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 2);
    let (status, _) = call(
        &s,
        Method::POST,
        url,
        Some(json!({"name": "Bad", "command": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        call(&s, Method::GET, "/api/v1/projects/nope/setup-steps", None)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[test]
fn base64_matches_the_standard_alphabet() {
    assert_eq!(base64(b""), "");
    assert_eq!(base64(b"f"), "Zg==");
    assert_eq!(base64(b"fo"), "Zm8=");
    assert_eq!(base64(b"foobar"), "Zm9vYmFy");
}

#[test]
fn default_names_resolve() {
    let p = crate::db::projects::Project {
        id: 1,
        name: "s".into(),
        slug: "s".into(),
        code: "SSS".into(),
        kind: "laravel-app".into(),
        repository_url: None,
        repository_identity: None,
        source_access: "github_app".into(),
        default_branch: Some("trunk".into()),
        root: None,
        node: None,
        instructions: None,
        mail: orbit_proto::DevelopmentMail::default(),
        php_version: Some("8.5".into()),
        bun_version: None,
        icon: None,
        icon_revision: 0,
        external_domains: Vec::new(),
        egress_allow_domains: Vec::new(),
        app_bundle_ids: Vec::new(),
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    assert_eq!(resolve_name(&p, "trunk"), "default");
    assert_eq!(resolve_name(&p, "default"), "default");
    assert_eq!(resolve_name(&p, "x"), "x");
}

#[laravel::test(app = crate::app::testing)]
async fn create_classifies_instance_routes_using_the_nodes_cluster_tld(app: Application) {
    let s = state(&app).await;
    nodes().await;
    let now = Utc::now();
    let cluster = db::clusters::insert(
        &db::clusters::Fields {
            name: "dev".into(),
            tld: Some("test".into()),
        },
        now,
    )
    .await
    .unwrap();
    db::clusters::add_member(cluster, "dev", now).await.unwrap();
    db::clusters::set_router(
        cluster,
        Some("dev"),
        Some("active"),
        None,
        db::clusters::State::Active,
        now,
    )
    .await
    .unwrap();

    for (slug, domain, publication) in [
        ("public-site", "orbit.example.com", "public"),
        ("orbit", "orbit.test", "private"),
    ] {
        project(&s, slug, "laravel-app").await;
        let (status, body) = create(
            &s,
            json!({"project": slug, "node": "dev", "name": "default", "domain": domain}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
        let routes = db::routes::for_instance(id).await.unwrap();
        assert_eq!(routes.len(), 1, "{domain}");
        assert_eq!(routes[0].domain, domain);
        assert_eq!(routes[0].publication, publication, "{domain}");
        settle(&s, &body["data"]).await;
    }
}

#[laravel::test(app = crate::app::testing)]
async fn create_reserves_the_instance_route_with_its_domain(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    project(&s, "pkg", "laravel-package").await;
    let (status, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;
    let routes = crate::db::routes::for_instance(id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].domain, "shop.orbit");
    assert_eq!(routes[0].publication, "private");
    assert_eq!(routes[0].node, "dev");
    // The node is offline: the create failed, and its Route is failed without the node; the domain stays reserved.
    assert_eq!(routes[0].status, "failed");
    let (_, op) = call(
        &s,
        Method::GET,
        &format!(
            "/api/v1/operations/{}",
            body["data"]["id"].as_str().unwrap()
        ),
        None,
    )
    .await;
    assert!(
        !op["data"]["error"]
            .as_str()
            .unwrap()
            .contains("withdrawing the Route also failed"),
        "{op}"
    );

    // A domain another Route holds refuses the create and records no Instance.
    project(&s, "blog", "laravel-app").await;
    let (status, body) = create(
        &s,
        json!({"project": "blog", "node": "dev", "name": "default", "domain": "shop.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "route.domain_conflict");
    let blog = crate::db::projects::get_project("blog")
        .await
        .unwrap()
        .unwrap();
    assert!(idb::by_name(blog.id, "default").await.unwrap().is_none());

    // A package serves no pages, so it gets no Route.
    let (status, body) = create(
        &s,
        json!({"project": "pkg", "node": "dev", "name": "default", "domain": "pkg.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// A monorepo at the checkout root `.` serves no web pages: its Instances answer no `web_port` and take a domain only
/// with a web root of their own.
#[laravel::test(app = crate::app::testing)]
async fn a_monorepo_at_the_checkout_root_serves_no_web(app: Application) {
    let s = state(&app).await;
    nodes().await;
    for slug in ["mono", "tree"] {
        project(&s, slug, "monorepo").await;
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/projects/{slug}"),
            Some(json!({"root": "."})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
    }
    let shown = |id: i64| {
        let s = &s;
        async move { call(s, Method::GET, &format!("{I}/{id}"), None).await.1 }
    };

    let (status, body) = create(
        &s,
        json!({"project": "mono", "node": "dev", "name": "default", "domain": "mono.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.to_string().contains("checkout root"), "{body}");
    let mono = crate::db::projects::get_project("mono")
        .await
        .unwrap()
        .unwrap();
    assert!(idb::by_name(mono.id, "default").await.unwrap().is_none());

    let (status, body) = create(
        &s,
        json!({"project": "mono", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;
    let v = shown(body["data"]["input"]["instance_id"].as_i64().unwrap()).await;
    assert_eq!(v["data"]["effective_root"], ".", "{v}");
    assert_eq!(v["data"]["web_port"], Value::Null, "{v}");

    // An Instance with a web root of its own serves it, with a domain.
    let (status, body) = create(
        &s,
        json!({"project": "tree", "node": "dev", "name": "default",
               "root": "apps/web/public", "domain": "tree.orbit"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;
    let v = shown(body["data"]["input"]["instance_id"].as_i64().unwrap()).await;
    assert_eq!(v["data"]["web_port"], 8080, "{v}");
}

/// A deploy is the default's alone, takes an optional full commit, and holds the default: a second deploy and a clone
/// wait for it (Orbit's `instance.default_seed_in_flight`).
#[laravel::test(app = crate::app::testing)]
async fn a_deploy_holds_the_default_and_refuses_clones_meanwhile(app: Application) {
    let s = state(&app).await;
    nodes().await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let url = format!("{I}/{id}/deploy");
    let (st, body) = call(&s, Method::POST, &url, Some(json!({"commit": "abc"}))).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // A clone is admitted while no deploy runs.
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;
    let copy = body["data"]["input"]["instance_id"].as_i64().unwrap();
    // A deploy that is still running holds the default.
    let running = crate::operations::record(
        "dev",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": id}),
    )
    .await
    .unwrap();
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "other"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.default_seed_in_flight");
    let (st, body) = call(&s, Method::POST, &url, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "operation.target_busy");
    let mut done = running.clone();
    done.status = db::Status::Failed;
    db::finish_operation(&done).await.unwrap();
    // Only the default deploys.
    let (st, body) = call(&s, Method::POST, &format!("{I}/{copy}/deploy"), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.deploy_unsupported");
    let (st, body) = call(
        &s,
        Method::POST,
        &url,
        Some(json!({"commit": "0123456789abcdef0123456789abcdef01234567"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.deploy");
    assert_eq!(
        body["data"]["input"]["commit"],
        "0123456789abcdef0123456789abcdef01234567"
    );
    settle(&s, &body["data"]).await;
}

/// An agent that answers each action as a finished one would: a create with a container and a seed, every other
/// action with an empty result.
fn answering_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| {
            Ok(if kind == orbit_proto::action::INSTANCE_CREATE {
                json!({"container": "instance-1", "address": "10.253.0.30", "branch": "main",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "seed": {"snapshot": "seed-0123456789abcdef0123456789abcdef01234567"},
                    "conn": {"environment_id": "env-1", "version": "0.7.2"},
                    "mail": {"proxy": {"status": "applied"}, "mailer": {"status": "changed"}},
                    "phases": {"mail": {"state": "done"}}, "started": []})
            } else {
                json!({"steps": []})
            })
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// The app-dev node `dev`, online with the fake agent's seal key.
async fn online_dev(s: &TestState) {
    nodes().await;
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
}

fn archive() -> Value {
    json!({"name": "seed-0123456789abcdef", "sha256": "ab".repeat(32), "bytes": 4096})
}

/// Where the Hub keeps a seed archive, and what carries it to the node: from the Hub's own store over the bulk lane or
/// through the node's in-bucket, and for an archive an earlier Hub release took from its seed bucket. A node with another
/// Hub's key gets none.
#[laravel::test(app = answering_agent)]
async fn a_seed_archive_reaches_its_node_the_way_the_node_can_read_it(app: Application) {
    use crate::bulk::{Carrier, Kind};
    use crate::objects::{Place, discard_seed, hand_over_seed};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let p = s.subject_prefix.clone();
    let store = |name: &'static str| {
        let state = (*s).clone();
        async move {
            let (place, kind) = (Place::SeedArchives, Kind::SeedArchive);
            let data = &mut &b"seed"[..];
            state
                .artifacts
                .put(place, name, kind, data, 9)
                .await
                .unwrap();
        }
    };
    nodes().await;
    let dev = orbit_hub_core::testing::wire("dev").await;
    store("seed-bulk-0001").await;
    crate::bulk::test_ready(&s, &["dev"]).await;
    let carried = hand_over_seed(&s, "dev", "seed-bulk-0001").await;
    assert_eq!(carried, Ok(Carrier::Bulk));
    assert!(s.artifacts.open(Place::In(&dev), "seed-bulk-0001").is_ok());
    discard_seed(&s, Some(Carrier::Bulk), "dev", "seed-bulk-0001").await;
    for place in [Place::In(&dev), Place::SeedArchives] {
        assert!(s.artifacts.open(place, "seed-bulk-0001").is_err());
    }
    assert!(agent.object_moves().is_empty());

    store("seed-nats-0001").await;
    crate::bulk::test_report(&s, "dev", true, None);
    let carried = hand_over_seed(&s, "dev", "seed-nats-0001").await;
    assert_eq!(carried, Ok(Carrier::Nats));
    let in_bucket = format!("{p}-in-{dev}");
    assert_eq!(
        agent.get_object(&in_bucket, "seed-nats-0001").as_deref(),
        Some(&b"seed"[..])
    );
    discard_seed(&s, Some(Carrier::Nats), "dev", "seed-nats-0001").await;
    assert_eq!(agent.stored_object_count(), 0);

    let before = agent.object_moves().len();
    crate::bulk::test_ready(&s, &["dev"]).await;
    let carried = hand_over_seed(&s, "dev", "seed-former-01").await;
    assert_eq!(carried, Ok(Carrier::Nats));
    discard_seed(&s, Some(Carrier::Nats), "dev", "seed-former-01").await;
    assert_eq!(
        agent.object_moves()[before..],
        [
            format!("{p}-seed-archives -> {in_bucket}: seed-former-01"),
            format!("{in_bucket} -> deleted: seed-former-01"),
            format!("{p}-seed-archives -> deleted: seed-former-01"),
        ]
    );
}

/// [`answering_agent`] on a Hub whose bulk lane has no address.
fn unreachable_hub() -> Application {
    crate::app::testing_with(|s| {
        s.bulk.endpoint = None;
        let agent = crate::bus::fake::Agent::new(|kind, _| {
            Ok(if kind == orbit_proto::action::INSTANCE_CREATE {
                json!({"container": "instance-1", "address": "10.253.0.30", "branch": "main",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "seed": {"snapshot": "seed-0123456789abcdef0123456789abcdef01234567"},
                    "conn": {"environment_id": "env-1", "version": "0.7.2"},
                    "phases": {}, "started": []})
            } else {
                json!({"steps": []})
            })
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A seed archive that an earlier release put into the NATS seed bucket is read from there, also by a ready node on a Hub
/// whose lane has no address: nothing of it needs the lane. A node with another Hub's key still gets none, and an archive
/// in the Hub's own store needs the address.
#[laravel::test(app = unreachable_hub)]
async fn a_create_reads_a_former_seed_without_a_bulk_address(app: Application) {
    use crate::bulk::Kind;
    use crate::objects::Place;

    let s = state(&app).await;
    online_dev(&s).await;
    let dev = orbit_hub_core::testing::wire("dev").await;
    let agent = s.bus.agent().unwrap().clone();
    let kept = json!({"name": "seed-kept-000001", "sha256": "ab".repeat(32), "bytes": 4});
    let (place, kind) = (Place::SeedArchives, Kind::SeedArchive);
    let data = &mut &b"seed"[..];
    s.artifacts
        .put(place, "seed-kept-000001", kind, data, 9)
        .await
        .unwrap();
    let other = "A".repeat(43);
    for (slug, seed, pinned, refused) in [
        ("shop", archive(), None, None),
        (
            "blog",
            archive(),
            Some(&*other),
            Some(crate::bulk::PIN_MISMATCH),
        ),
        ("docs", kept, None, Some(crate::bulk::NO_ENDPOINT)),
    ] {
        project(&s, slug, "laravel-app").await;
        match pinned {
            Some(pinned) => crate::bulk::test_report(&s, "dev", true, Some(pinned)),
            None => crate::bulk::test_ready(&s, &["dev"]).await,
        }
        let before = agent.object_moves().len();
        let (st, body) = create(
            &s,
            json!({"project": slug, "node": "dev", "name": "default", "seed_archive": seed}),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{body}");
        let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
        let moves = agent.object_moves().split_off(before);
        let creates = agent.runs();
        let mut creates = creates
            .iter()
            .filter(|r| r.kind == orbit_proto::action::INSTANCE_CREATE);
        if let Some(code) = refused {
            assert_eq!(op["error_code"], code, "{op}");
            assert!(moves.is_empty(), "{moves:?}");
            assert_eq!(creates.count(), 1);
            continue;
        }
        assert_eq!(op["status"], "succeeded", "{op}");
        let made = creates.next_back().unwrap();
        assert!(made.params["seed_archive"].get("carrier").is_none());
        let (name, p) = (seed["name"].as_str().unwrap(), &s.subject_prefix);
        assert_eq!(
            moves,
            [
                format!("{p}-seed-archives -> {p}-in-{dev}: {name}"),
                format!("{p}-in-{dev} -> deleted: {name}"),
                format!("{p}-seed-archives -> deleted: {name}"),
            ]
        );
    }
}

/// An adopted seed: the default's container comes from the archive, and its `.env` keeps its own key, so the default
/// records none and its copies render none.
#[laravel::test(app = answering_agent)]
async fn a_default_adopts_a_seed_archive_and_keeps_its_own_key(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let dev = orbit_hub_core::testing::wire("dev").await;
    project(&s, "shop", "laravel-app").await;
    let upload = |bytes: Vec<u8>| {
        s.app
            .request(Method::POST, "/api/v1/seed-archives")
            .header("content-type", "application/octet-stream")
            .header("content-length", bytes.len().to_string())
            .body(bytes)
    };
    let bad = upload(b"this is not an archive".to_vec()).await;
    assert_eq!(
        bad.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        bad.text()
    );
    assert!(s.bus.agent().unwrap().object_moves().is_empty());
    let upload_size = 3 * 1024 * 1024;
    let mut body = vec![0; upload_size];
    body[257..262].copy_from_slice(b"ustar");
    let response = upload(body.clone()).await;
    assert_eq!(
        response.status(),
        StatusCode::CREATED,
        "{}",
        response.text()
    );
    let response: Value = serde_json::from_str(&response.text()).unwrap();
    let archive = &response["data"];
    assert_eq!(archive["bytes"], body.len());
    {
        use sha2::Digest as _;
        assert_eq!(
            archive["sha256"],
            format!("{:x}", sha2::Sha256::digest(&body))
        );
    }
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default", "seed_archive": archive}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    // The Conn Server the create ran is recorded with the environment id the node reported.
    assert_eq!(op["result"]["conn"]["environment_id"], "env-1", "{op}");
    let (_, shown) = call(&s, Method::GET, &format!("{I}/{id}"), None).await;
    assert_eq!(
        shown["data"]["conn"],
        json!({"environment_id": "env-1", "url": "http://10.44.0.5:3800"})
    );
    let i = idb::get(id).await.unwrap().unwrap();
    assert!(
        !i.environment.contains_key("APP_KEY"),
        "{:?}",
        i.environment
    );
    assert_eq!(i.status, status::ACTIVE);
    assert_eq!(op["result"]["mail"]["mailer"]["status"], "changed");
    assert_eq!(op["result"]["phases"]["mail"]["state"], "done");
    let runs = s.bus.agent().unwrap().runs();
    let made = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .unwrap();
    assert_eq!(&made.params["seed_archive"], archive);
    assert_eq!(made.params["seed"], true);
    assert_eq!(made.params["base_branch"], "main");
    assert_eq!(made.params["mail"], "mailpit");
    // The archive waited in the Hub's store. This node has no bulk lane, so it went to the node's in-bucket before the
    // create, and left both places once the create succeeded.
    let name = archive["name"].as_str().unwrap();
    let p = &s.subject_prefix;
    assert_eq!(
        s.bus.agent().unwrap().object_moves(),
        vec![
            format!("{p}-in-{dev}: {name} ({upload_size} bytes)"),
            format!("{p}-in-{dev} -> deleted: {name}"),
        ]
    );
    let content = made.params["environment"]["content"].as_str().unwrap();
    assert!(!content.contains("APP_KEY"), "{content}");
    assert!(
        !made.params["environment"]["merge"]["own"]
            .as_array()
            .unwrap()
            .contains(&json!("APP_KEY"))
    );

    // A copy keeps the seed's key and applies the Project's current mail policy.
    assert_eq!(
        call(
            &s,
            Method::PATCH,
            "/api/v1/projects/shop",
            Some(json!({"mail": "project"}))
        )
        .await
        .0,
        StatusCode::OK
    );
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    let copy = idb::get(body["data"]["input"]["instance_id"].as_i64().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert!(!copy.environment.contains_key("APP_KEY"));
    let runs = s.bus.agent().unwrap().runs();
    let made = runs
        .iter()
        .rfind(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .unwrap();
    assert_eq!(made.params["mail"], "project");
    // A copy's branch that the origin lacks starts at the Project's default branch.
    assert_eq!(made.params["base_branch"], "main");
}

#[laravel::test(app = crate::app::testing)]
async fn a_seed_archive_is_only_for_a_default_and_must_be_whole(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "shop", "laravel-app").await;
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature", "seed_archive": archive()}),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body.to_string().contains("only a Project's default"),
        "{body}"
    );
    for bad in [
        json!({"name": "short", "sha256": "ab".repeat(32), "bytes": 1}),
        json!({"name": "seed-0123456789abcdef", "sha256": "AB".repeat(32), "bytes": 1}),
        json!({"name": "seed-0123456789abcdef", "sha256": "ab".repeat(32), "bytes": 0}),
        json!({"name": "seed-0123456789abcdef", "sha256": "ab".repeat(32), "bytes": 1, "x": 1}),
        json!("seed-0123456789abcdef"),
    ] {
        let (st, body) = create(
            &s,
            json!({"project": "shop", "node": "dev", "name": "default", "seed_archive": bad}),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("seed_archive"), "{body}");
    }
    assert!(idb::by_name(1, "default").await.unwrap().is_none());
    // An empty upload is refused before any store work.
    let (st, body) = call(&s, Method::POST, "/api/v1/seed-archives", None).await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

/// instance:setup runs the Project's list on an active development Instance and refuses anything else.
#[laravel::test(app = answering_agent)]
async fn setup_runs_the_admitted_list_on_an_active_development_instance(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let p = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let step = idb::SetupStep {
        name: "composer".into(),
        command: "composer install".into(),
        timeout_seconds: 240,
        inputs: vec!["composer.lock".into()],
    };
    idb::save_setup_steps(p.id, std::slice::from_ref(&step))
        .await
        .unwrap();
    let url = format!("{I}/{id}/setup");
    let (st, body) = call(&s, Method::POST, &url, None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.setup");
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = s.bus.agent().unwrap().runs();
    let run = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_SETUP)
        .unwrap();
    assert_eq!(run.params["steps"][0]["name"], "composer");
    assert_eq!(run.params["application"], "/srv/workspace");

    idb::set_status(id, status::FAILED, Utc::now())
        .await
        .unwrap();
    let (st, body) = call(&s, Method::POST, &url, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.setup_unavailable");
    let (st, _) = call(&s, Method::POST, &format!("{I}/999/setup"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// instance:setup keeps decrypted setup-step commands out of the accepted and stored Operation.
#[laravel::test(app = answering_agent)]
async fn setup_keeps_step_commands_out_of_operation_params_and_show(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let p = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let secret = "super-secret-setup-token-98765";
    let step = idb::SetupStep {
        name: "auth".into(),
        command: format!("export TOKEN={secret} && composer install"),
        timeout_seconds: 240,
        inputs: vec!["composer.lock".into()],
    };
    idb::save_setup_steps(p.id, std::slice::from_ref(&step))
        .await
        .unwrap();

    let (st, accepted) = call(&s, Method::POST, &format!("{I}/{id}/setup"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{accepted}");
    let op_id = accepted["data"]["id"].as_str().unwrap();
    assert_eq!(accepted["data"]["input"], json!({"instance_id": id}));
    assert!(!accepted.to_string().contains(secret), "{accepted}");
    assert!(
        !accepted.to_string().contains("composer install"),
        "{accepted}"
    );

    let raw_params: String = crate::db::sql("SELECT params FROM operations WHERE id = ?1")
        .unwrap()
        .bind(op_id)
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw_params.contains(secret), "{raw_params}");
    assert!(!raw_params.contains("composer install"), "{raw_params}");

    let op = crate::api::tests::finished(&s, op_id).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["input"], json!({"instance_id": id}));
    assert!(!op.to_string().contains(secret), "{op}");
    assert!(!op.to_string().contains("composer install"), "{op}");

    // The agent received the command.
    let runs = s.bus.agent().unwrap().runs();
    let run = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_SETUP)
        .unwrap();
    assert_eq!(run.params["steps"][0]["command"], step.command);
}

fn failing_setup_agent() -> Application {
    crate::app::testing_with(|state| {
        with_agent(state, |kind, params| {
            if kind == orbit_proto::action::INSTANCE_SETUP {
                assert_eq!(params["steps"][0]["name"], "current");
                assert_eq!(params["steps"][0]["command"], "exit 17");
                return Err(orbit_proto::ActionError::coded(
                    "instance.setup_step_failed",
                    "step current failed: command exited with status 17",
                ));
            }
            Ok(json!({}))
        });
    })
}

#[laravel::test(app = failing_setup_agent)]
async fn setup_loads_the_current_encrypted_steps_after_wake_and_records_failure(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let project = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let old = idb::SetupStep {
        name: "old".into(),
        command: "true".into(),
        timeout_seconds: 900,
        inputs: Vec::new(),
    };
    idb::save_setup_steps(project.id, std::slice::from_ref(&old))
        .await
        .unwrap();
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(orbit_proto::action::INSTANCE_WAKE);

    let (st, accepted) = call(&s, Method::POST, &format!("{I}/{id}/setup"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{accepted}");
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while agent.pending_count() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("setup reached the held wake");
    let current = idb::SetupStep {
        name: "current".into(),
        command: "exit 17".into(),
        ..old
    };
    idb::save_setup_steps(project.id, &[current]).await.unwrap();
    s.bus.release_held();

    let id = accepted["data"]["id"].as_str().unwrap();
    let op = crate::api::tests::finished(&s, id).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(
        op["error"],
        "instance.setup_step_failed: step current failed: command exited with status 17"
    );
    crate::api::tests::assert_operations_hold_none_of(&["exit 17"]).await;
    let deleted_table: i64 =
        db::sql("SELECT count(*) FROM sqlite_schema WHERE name = 'operation_secrets'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
    assert_eq!(deleted_table, 0);
}

/// Gives the test Hub an agent that answers each action with `answer`.
fn with_agent(s: &mut crate::AppState, answer: crate::bus::fake::Answer) {
    let agent = crate::bus::fake::Agent::new(answer);
    s.bus = std::sync::Arc::new(
        crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
    );
}

/// The agent finds the default at its commit with its seed: it only converges and starts the Processes it is sent.
fn unchanged(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind != orbit_proto::action::INSTANCE_DEPLOY {
        return Ok(json!({}));
    }
    let started: Vec<Value> = params["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| json!({"process_id": p["process_id"], "state": "active"}))
        .collect();
    Ok(json!({"deployed": false, "commit": "abc1234", "seed": "seed-abc1234", "started": started}))
}

/// The agent's deploy fails after the Processes phase.
fn refused(kind: &str, _: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == orbit_proto::action::INSTANCE_DEPLOY {
        Err("check: deployment.processes_inactive: queue is not active".into())
    } else {
        Ok(json!({}))
    }
}

fn unchanged_app() -> Application {
    crate::app::testing_with(|s| with_agent(s, unchanged))
}

fn refused_app() -> Application {
    crate::app::testing_with(|s| with_agent(s, refused))
}

/// The default on an online node `dev` with three Project processes: `web` new, `queue` changed since its Process
/// was installed, and `gone` moved to production while its Process still runs. Answers the default's id.
async fn default_with_definitions(s: &TestState) -> i64 {
    online_dev(s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(id, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let project = idb::get(id).await.unwrap().unwrap().project_id;
    let define = |name: &'static str, env: &'static str, command: &'static str| async move {
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: format!("id-{name}"),
                project_id: project,
                name: name.into(),
                environments: vec![env.into()],
                spec: json!({"runtime": "systemd", "command": [command]})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    };
    define("web", "development", "/bin/web").await;
    define("queue", "development", "/bin/queue-new").await;
    define("gone", "production", "/bin/gone").await;
    for (name, command) in [("queue", "/bin/queue-old"), ("gone", "/bin/gone")] {
        let p = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "dev".into(),
                instance_id: Some(id),
                project_process_id: Some(format!("id-{name}")),
                name: name.into(),
                runtime: "systemd".into(),
                spec: json!({"command": [command], "working_directory": "/srv/workspace"})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(p.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();
    }
    id
}

/// The Instance's Processes, sorted by name: name, status and command.
async fn processes_of(id: i64) -> Vec<(String, String, Value)> {
    let mut all: Vec<_> =
        db::processes::list_processes(&db::processes::Owner::Instance(id), None, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.status, p.spec["command"].clone()))
            .collect();
    all.sort_by(|a, b| a.0.cmp(&b.0));
    all
}

/// A deploy that finds no new commit still applies the changed Project processes, as Orbit's deploy of the default
/// does: the agent converged the units to the order's list, so the new Process is active, the changed one has its new
/// spec, and the moved one is gone.
#[laravel::test(app = unchanged_app)]
async fn a_deploy_without_a_new_commit_applies_changed_process_definitions(app: Application) {
    let s = state(&app).await;
    let id = default_with_definitions(&s).await;
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["deployed"], false);
    assert_eq!(done["result"]["processes_removed"], json!(["gone"]));
    let got = processes_of(id).await;
    assert_eq!(
        got,
        [
            ("queue".into(), "active".into(), json!(["/bin/queue-new"])),
            ("web".into(), "active".into(), json!(["/bin/web"])),
        ]
    );
    // The order carried the plan: both wanted Processes, not the moved one.
    let runs = s.bus.agent().unwrap().runs();
    let mut sent: Vec<_> = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_DEPLOY)
        .unwrap()
        .params["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_owned())
        .collect();
    sent.sort();
    assert_eq!(sent, ["queue", "web"]);
}

/// A failed deploy leaves every Process record as it was: no new Process, the old spec, the moved one still active.
#[laravel::test(app = refused_app)]
async fn a_failed_deploy_leaves_the_process_records_unchanged(app: Application) {
    let s = state(&app).await;
    let id = default_with_definitions(&s).await;
    let before = processes_of(id).await;
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    let after = processes_of(id).await;
    assert_eq!(after, before);
    assert_eq!(
        after,
        [
            ("gone".into(), "active".into(), json!(["/bin/gone"])),
            ("queue".into(), "active".into(), json!(["/bin/queue-old"])),
        ]
    );
}

fn step_failed_app() -> Application {
    crate::app::testing_with(|s| {
        with_agent(s, |kind, params| {
            if kind == orbit_proto::action::INSTANCE_DEPLOY {
                assert_eq!(params["application"], "/srv/workspace/apps/web");
                assert_eq!(params["steps"][0]["inputs"], json!(["apps/web"]));
                return Err(orbit_proto::ActionError::coded(
                    "deployment.step_failed",
                    "step build failed: command exited with status 17",
                )
                .in_phase("steps"));
            }
            Ok(json!({}))
        });
    })
}

#[laravel::test(app = step_failed_app)]
async fn a_dev_deploy_uses_the_app_folder_and_preserves_a_required_step_failure(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let project = db::projects::get_project("shop").await.unwrap().unwrap();
    let mut fields = db::projects::ProjectFields::from(&project);
    fields.root = Some("apps/web/public".into());
    db::projects::update_project(project.id, &fields, Utc::now())
        .await
        .unwrap();
    let (st, step) = call(
        &s,
        Method::POST,
        "/api/v1/projects/shop/dev-deploy-steps",
        Some(json!({"name": "build", "command": "exit 17", "inputs": ["apps/web/"]})),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{step}");

    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let done = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], "deployment.step_failed", "{done}");
    assert_eq!(
        done["error"],
        "steps: deployment.step_failed: step build failed: command exited with status 17",
        "{done}"
    );
}

fn attach_on_create_app() -> Application {
    crate::app::testing_with(|s| {
        with_agent(s, |kind, _params| {
            Ok(match kind {
                orbit_proto::action::INSTANCE_CREATE => json!({
                    "container": "instance-1",
                    "address": "10.253.0.20",
                    "branch": "main",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "conn": {"environment_id": "env-1"},
                    "seed": {"snapshot": "seed-0123456"},
                    "started": [],
                    "timings": {}
                }),
                orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT => {
                    json!({"environment": {"status": "changed"}, "access": {"changed": true}})
                }
                _ => json!({}),
            })
        });
    })
}

#[laravel::test(app = attach_on_create_app)]
async fn create_instance_attaches_requested_databases_and_validates_inputs(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes().await;
    db::set_role("db", "database", "active", Utc::now())
        .await
        .unwrap();
    for node in ["dev", "db"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    project(&s, "shop", "laravel-app").await;

    let server = db::databases::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
        .await
        .unwrap()
        .unwrap();
    db::databases::set_server_active(server, "10.44.0.6", None, Utc::now())
        .await
        .unwrap();
    let db_main = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop-main",
            driver: "pgsql",
            server_id: server,
            database: "shop_main",
            locale: None,
            username: "shop_main",
            password: "main-db-secret",
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::databases::set_database_status(db_main, "active", Utc::now())
        .await
        .unwrap();
    let db_analytics = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop-analytics",
            driver: "pgsql",
            server_id: server,
            database: "shop_analytics",
            locale: None,
            username: "shop_analytics",
            password: "analytics-db-secret",
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::databases::set_database_status(db_analytics, "active", Utc::now())
        .await
        .unwrap();
    let _db_pending = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop-pending",
            driver: "pgsql",
            server_id: server,
            database: "shop_pending",
            locale: None,
            username: "shop_pending",
            password: "pending-secret",
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();

    // Missing database -> 404 not_found.
    let (st, res) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default", "databases": ["no-such-db"]}),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{res}");
    assert_eq!(code(&res), "not_found");

    // Pending/inactive database -> 409 operation.target_busy.
    let (st, res) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default", "databases": ["shop-pending"]}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "operation.target_busy");

    // Duplicate prefixes -> 422 validation.failed.
    let (st, res) = create(
        &s,
        json!({
            "project": "shop",
            "node": "dev",
            "name": "default",
            "databases": ["shop-main", {"slug": "shop-analytics", "prefix": "DB"}]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    assert_eq!(code(&res), "validation.failed");

    // Valid attach-on-create with two databases (default DB + custom ANALYTICS prefix).
    agent.hold_kind(orbit_proto::action::INSTANCE_CREATE);
    let (st, res) = create(
        &s,
        json!({
            "project": "shop",
            "node": "dev",
            "name": "default",
            "databases": ["shop-main", {"slug": "shop-analytics", "prefix": "ANALYTICS"}]
        }),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    agent.wait_for_held_receipt().await;
    for slug in ["shop-main", "shop-analytics"] {
        let (st, busy) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/database-connections/{slug}"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "operation.target_busy");
    }
    s.bus.release_held();
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    // The databases travel in the create order, which writes them before the setup steps; no attach follows it.
    let runs = agent.runs();
    assert!(
        !runs
            .iter()
            .any(|r| r.kind == orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT),
        "{runs:?}"
    );
    let create = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .expect("instance.create ran");
    let keys: Vec<(&str, &str)> = create.params["attachments"]["environment"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kv| (kv["key"].as_str().unwrap(), kv["value"].as_str().unwrap()))
        .collect();
    assert!(
        keys.contains(&("DB_PASSWORD", "main-db-secret")),
        "{keys:?}"
    );
    assert!(keys.contains(&("DB_HOST", "10.44.0.6")), "{keys:?}");
    assert!(
        keys.contains(&("ANALYTICS_PASSWORD", "analytics-db-secret")),
        "{keys:?}"
    );
    assert_eq!(
        create.params["attachments"]["access"]["endpoints"],
        json!([{"address": "10.44.0.6", "port": 5432}])
    );
    assert!(create.params["steps"].is_array());
    assert_eq!(
        done["result"]["databases"].as_array().unwrap().len(),
        2,
        "{done}"
    );

    let inst = idb::by_name(
        db::projects::get_project("shop").await.unwrap().unwrap().id,
        "default",
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(inst.status, status::ACTIVE);
    let targets = db::databases::targets(inst.id).await.unwrap();
    assert!(
        targets
            .iter()
            .any(|t| t.database.id == db_main && t.prefix == "DB")
    );
    assert!(
        targets
            .iter()
            .any(|t| t.database.id == db_analytics && t.prefix == "ANALYTICS")
    );
    crate::api::tests::assert_operations_hold_none_of(&["main-db-secret", "analytics-db-secret"])
        .await;
}

fn deploying_app() -> Application {
    crate::app::testing_with(|s| {
        with_agent(s, |kind, _params| {
            Ok(match kind {
                orbit_proto::action::INSTANCE_CREATE => json!({
                    "container": "instance-1",
                    "address": "10.253.0.20",
                    "branch": "main",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "conn": {"environment_id": "env-1"},
                    "seed": {"snapshot": "seed-0123456"},
                    "started": [],
                    "timings": {},
                    "automatic_sleep": true,
                }),
                orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT => {
                    json!({"environment": {"status": "changed"}, "access": {"changed": true}})
                }
                orbit_proto::action::INSTANCE_DEPLOY => json!({
                    "deployed": true,
                    "commit": "89abcdef0123456789abcdef0123456789abcdef",
                    "seed": {"snapshot": "seed-89abcdef"},
                    "started": [],
                    "automatic_sleep": true,
                }),
                orbit_proto::action::INSTANCE_WAKE => {
                    json!({"wake": "resumed", "automatic_sleep": true})
                }
                _ => json!({}),
            })
        });
    })
}

/// A database attached after the create (`instance:database:add`) reaches the default's deploy order with its stored
/// values and the container's access, so the node takes it out for the seed it retakes: seed-<commit> holds no live
/// credential. Before any attachment the deploy sends none.
#[laravel::test(app = deploying_app)]
async fn a_deploy_after_database_add_seeds_without_the_credentials(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes().await;
    db::set_role("db", "database", "active", Utc::now())
        .await
        .unwrap();
    for node in ["dev", "db"] {
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
    project(&s, "shop", "laravel-app").await;
    let server = db::databases::upsert_server("pg", "pgsql", "db", "18", 5432, Utc::now())
        .await
        .unwrap()
        .unwrap();
    db::databases::set_server_active(server, "10.44.0.6", None, Utc::now())
        .await
        .unwrap();
    let main = db::databases::insert_database(
        &db::databases::NewDatabase {
            slug: "shop-main",
            driver: "pgsql",
            server_id: server,
            database: "shop_main",
            locale: None,
            username: "shop_main",
            password: "main-db-secret",
            acl_rules: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::databases::set_database_status(main, "active", Utc::now())
        .await
        .unwrap();
    let (st, res) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let id = done["result"]["instance_id"].as_i64().unwrap();
    let deploy = async || {
        let (st, res) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == orbit_proto::action::INSTANCE_DEPLOY)
            .expect("instance.deploy ran")
            .params
    };
    assert!(deploy().await["attachments"].is_null());

    // Default sleeps automatically after deploy; wake before attaching a database.
    let (st, res) = call(&s, Method::POST, &format!("{I}/{id}/wake"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let (st, res) = call(
        &s,
        Method::PUT,
        &format!("{I}/{id}/database-connections/shop-main"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");

    let params = deploy().await;
    let keys: Vec<(&str, &str)> = params["attachments"]["environment"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kv| (kv["key"].as_str().unwrap(), kv["value"].as_str().unwrap()))
        .collect();
    assert!(
        keys.contains(&("DB_PASSWORD", "main-db-secret")),
        "{keys:?}"
    );
    assert!(keys.contains(&("DB_USERNAME", "shop_main")), "{keys:?}");
    assert_eq!(
        params["attachments"]["access"]["endpoints"],
        json!([{"address": "10.44.0.6", "port": 5432}])
    );
}

/// A create without databases sends no attachments, so the node neither attaches nor detaches around the seed.
#[laravel::test(app = attach_on_create_app)]
async fn create_without_databases_sends_no_attachments(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    nodes().await;
    db::record_seal_key("dev", &agent.seal_key("dev"))
        .await
        .unwrap();
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    project(&s, "shop", "laravel-app").await;
    let (st, res) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let done = crate::api::tests::finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let create = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .expect("instance.create ran");
    assert!(create.params["attachments"].is_null(), "{}", create.params);
}

/// A copy keeps a Project process stopped that is stopped on purpose on its default, as Orbit's `desiredFor`: its
/// record is `stopped`, and the create installs the unit without starting it. Every other Project process runs.
#[laravel::test(app = answering_agent)]
async fn a_copy_keeps_a_process_stopped_that_its_default_stopped(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let default = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(default, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let project = idb::get(default).await.unwrap().unwrap().project_id;
    for (name, desired) in [("horizon", "stopped"), ("web", "running")] {
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: format!("id-{name}"),
                project_id: project,
                name: name.into(),
                environments: vec!["development".into()],
                spec: json!({"runtime": "systemd", "command": [format!("/bin/{name}")]})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let p = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "dev".into(),
                instance_id: Some(default),
                project_process_id: Some(format!("id-{name}")),
                name: name.into(),
                runtime: "systemd".into(),
                spec: json!({"command": [format!("/bin/{name}")]})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: desired.into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(p.id, "active", None, None, Utc::now())
            .await
            .unwrap();
    }

    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let copy = body["data"]["input"]["instance_id"].as_i64().unwrap();

    let mut recorded: Vec<_> =
        db::processes::list_processes(&db::processes::Owner::Instance(copy), None, 100)
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.name, p.desired_state))
            .collect();
    recorded.sort();
    assert_eq!(
        recorded,
        [
            ("horizon".to_owned(), "stopped".to_owned()),
            ("web".to_owned(), "running".to_owned()),
        ]
    );
    let runs = s.bus.agent().unwrap().runs();
    let mut sent: Vec<_> = runs
        .iter()
        .find(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .unwrap()
        .params["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap().to_owned(), p["start"].clone()))
        .collect();
    sent.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        sent,
        [
            ("horizon".to_owned(), json!(false)),
            ("web".to_owned(), json!(true)),
        ]
    );
}

/// Fails the first `instance.create` as a Process that did not start; answers every later one.
fn failing_once_agent() -> Application {
    crate::app::testing_with(|s| {
        let failed = std::sync::atomic::AtomicBool::new(false);
        let agent = crate::bus::fake::Agent::new(move |kind, _| {
            if kind == orbit_proto::action::INSTANCE_CREATE
                && !failed.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(orbit_proto::ActionError::coded(
                    "process.start_failed",
                    "horizon exited",
                ));
            }
            Ok(if kind == orbit_proto::action::INSTANCE_CREATE {
                json!({"container": "instance-1", "address": "10.253.0.30", "branch": "main",
                    "commit": "0123456789abcdef0123456789abcdef01234567",
                    "seed": {"snapshot": "seed-0123456789abcdef0123456789abcdef01234567"},
                    "conn": {"environment_id": "env-1", "version": "0.7.2"},
                    "phases": {}, "started": []})
            } else {
                json!({"steps": []})
            })
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

#[laravel::test(app = crate::app::testing)]
async fn conn_rejects_an_invalid_linux_peer_and_keeps_the_mac_host(_app: Application) {
    nodes().await;
    let mut node = db::get_node("dev").await.unwrap().unwrap();
    node.wireguard_ip = None;
    assert_eq!(super::conn_address(&node).unwrap().to_string(), node.host);
    for address in ["203.0.113.1", "127.0.0.1", "invalid"] {
        node.wireguard_ip = Some(address.into());
        assert!(super::conn_address(&node).is_err());
    }
    node.platform = "macos".into();
    node.wireguard_ip = Some("10.44.0.17".into());
    assert_eq!(super::conn_address(&node).unwrap().to_string(), node.host);
}

#[laravel::test(app = failing_once_agent)]
async fn conn_uses_the_linux_peer_address_even_on_retry_after_relay_bootstrap(app: Application) {
    retry_linux_conn(app, false).await;
}

#[laravel::test(app = failing_once_agent)]
async fn conn_retry_repairs_the_url_even_after_the_environment_was_saved(app: Application) {
    retry_linux_conn(app, true).await;
}

async fn retry_linux_conn(app: Application, saved_environment: bool) {
    let s = state(&app).await;
    online_dev(&s).await;
    project(&s, "shop", "laravel-app").await;
    db::sql("UPDATE nodes SET wireguard_ip = '10.44.0.17' WHERE name = 'dev'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let req = json!({"project":"shop", "node":"dev", "name":"default"});
    let (st, body) = create(&s, req.clone()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    let first = db::conn::get(id).await.unwrap().unwrap();
    assert_eq!(first.url, format!("http://10.44.0.17:{}", first.port));

    // A previous Hub reserved the bootstrap address. Route setup can fail even
    // after the Hub recorded a successful Conn startup on another interface.
    if saved_environment {
        db::conn::set_environment_id(id, "env-1", Utc::now())
            .await
            .unwrap();
    }
    db::conn::relocate(id, "dev", "10.44.0.5", first.port, Utc::now())
        .await
        .unwrap();
    let (st, body) = create(&s, req).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let live = db::conn::get(id).await.unwrap().unwrap();
    assert_eq!(live.url, first.url);
    assert_eq!(live.environment_id.as_deref(), Some("env-1"));
    let runs = s.bus.agent().unwrap().runs();
    let creates: Vec<_> = runs
        .iter()
        .filter(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .collect();
    assert_eq!(creates.len(), 2);
    for order in creates {
        assert_eq!(order.params["conn"]["listen"], "10.44.0.17");
        assert_eq!(order.params["conn"]["port"], first.port);
    }
}

/// A create retry takes each Process's desired state from the default again (Orbit's `forCreateRetry`): the failed
/// attempt recorded horizon running, the default stopped horizon since, so the retry records it stopped and installs
/// its unit without starting it.
#[laravel::test(app = failing_once_agent)]
async fn a_create_retry_reads_the_default_s_desired_state_again(app: Application) {
    let s = state(&app).await;
    online_dev(&s).await;
    let default = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(default, "seed-abc1234", "abc1234", Utc::now())
        .await
        .unwrap();
    let project = idb::get(default).await.unwrap().unwrap().project_id;
    let mut on_default = Vec::new();
    for name in ["horizon", "web"] {
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: format!("id-{name}"),
                project_id: project,
                name: name.into(),
                environments: vec!["development".into()],
                spec: json!({"runtime": "systemd", "command": [format!("/bin/{name}")]})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let p = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "dev".into(),
                instance_id: Some(default),
                project_process_id: Some(format!("id-{name}")),
                name: name.into(),
                runtime: "systemd".into(),
                spec: json!({"command": [format!("/bin/{name}")]})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(p.id, "active", None, None, Utc::now())
            .await
            .unwrap();
        on_default.push(p.id);
    }
    let req = json!({"project": "shop", "node": "dev", "name": "feature"});

    let (st, body) = create(&s, req.clone()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    let copy = body["data"]["input"]["instance_id"].as_i64().unwrap();
    let desired = async || {
        let mut d: Vec<_> =
            db::processes::list_processes(&db::processes::Owner::Instance(copy), None, 100)
                .await
                .unwrap()
                .into_iter()
                .map(|p| (p.name, p.desired_state))
                .collect();
        d.sort();
        d
    };
    assert!(
        desired()
            .await
            .contains(&("horizon".to_owned(), "running".to_owned())),
        "the failed attempt keeps horizon running: {:?}",
        desired().await
    );

    db::processes::set_state(on_default[0], "active", Some("stopped"), None, Utc::now())
        .await
        .unwrap();
    let (st, body) = create(&s, req).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["input"]["instance_id"].as_i64(), Some(copy));
    let op = crate::api::tests::finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    assert_eq!(
        desired().await,
        [
            ("horizon".to_owned(), "stopped".to_owned()),
            ("web".to_owned(), "running".to_owned()),
        ]
    );
    let runs = s.bus.agent().unwrap().runs();
    let mut sent: Vec<_> = runs
        .iter()
        .rfind(|r| r.kind == orbit_proto::action::INSTANCE_CREATE)
        .unwrap()
        .params["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["name"].as_str().unwrap().to_owned(), p["start"].clone()))
        .collect();
    sent.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        sent,
        [
            ("horizon".to_owned(), json!(false)),
            ("web".to_owned(), json!(true)),
        ]
    );
}

/// The report a node sends once it applied `settings` (its app-dev role applied what they plan).
fn applied_report(
    node: &str,
    settings: &orbit_proto::RoleSettings,
    applied: bool,
) -> orbit_proto::state::NodeState {
    orbit_proto::state::NodeState {
        provider_clis: None,
        apt_auto_upgrades_disabled: None,
        fleet_root_ca_sha256: None,
        reboot_required: false,
        kernel: None,
        time: None,
        dns: None,
        wireguard_peer: None,
        wireguard: None,
        broker: None,
        dns_resolution: None,
        instance_power: Default::default(),
        remote_control: None,
        vm_observations: Default::default(),
        devices: None,
        device_settings: None,
        remote_control_terminal: None,
        remote_control_terminal_digest: None,
        vm_templates: Vec::new(),
        database_sizes: None,
        running_vm_templates: Vec::new(),
        vm_template_clis: None,
        lan_addresses: Vec::new(),
        agent: None,
        boot_id: None,
        seq: 0,
        extra_capabilities: Vec::new(),
        apple_signing_team_id: None,
        apple_signing_targets: Vec::new(),
        app_install_targets: Vec::new(),
        ios_delivery_targets: Default::default(),
        node: node.into(),
        observed_at: Utc::now(),
        tool_names: Default::default(),
        roles: std::collections::BTreeMap::from([(
            "app-dev".into(),
            orbit_proto::state::RoleState {
                planned: "with-nested".into(),
                applied: Some(if applied { "with-nested" } else { "before" }.into()),
                drift: vec![],
            },
        )]),
        tools: Default::default(),
        settings: "s".into(),
        reserved: Default::default(),
        role_settings: Some(settings.digest()),
        pki: None,
        runtimes: None,
        development_mail: None,
        conn_server: None,
        conn_server_observation: None,
        bridge_address: None,
        apt_repositories: Default::default(),
        firewall: None,
        tool_updates: Default::default(),
        tool_updates_checked_at: None,
        packages: Default::default(),
    }
}

/// A staged nested default needs the Project's fleet, a node that applied `nested_fleet` and names a source pair, and its
/// own name; it never takes a branch, domain, archive or databases. A Project's plain copies stay plain.
#[laravel::test(app = crate::app::testing)]
async fn a_staged_default_needs_a_fleet_and_a_node_that_applied_nesting(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "orbit", "laravel-app").await;
    let stage =
        json!({"project": "orbit", "node": "dev", "name": "orbit-default", "stage": "default"});
    let (status, body) = create(&s, stage.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "project.nested_fleet_required");

    let (status, res) = call(
        &s,
        Method::PATCH,
        "/api/v1/projects/orbit",
        Some(json!({"nested_fleet": {"api": "http://10.232.2.11:8080", "nodes": ["app-dev"]}})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    for bad in [
        json!({"project": "orbit", "node": "dev", "name": "default", "stage": "default"}),
        json!({"project": "orbit", "node": "dev", "name": "x", "stage": "copy"}),
        json!({"project": "orbit", "node": "dev", "name": "x", "stage": "default", "branch": "main"}),
    ] {
        let (status, body) = create(&s, bad.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
    }
    let (_, body) = create(&s, stage.clone()).await;
    assert_eq!(
        code(&body),
        "instance.nested_fleet_unavailable",
        "setting off"
    );

    let settings = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        nested_fleet_source: Some("orbit-instances-nested/orbit-base".into()),
        ..orbit_proto::RoleSettings::default()
    };
    db::node_settings::set_settings("dev", &settings)
        .await
        .unwrap();
    let (_, body) = create(&s, stage.clone()).await;
    assert_eq!(
        code(&body),
        "instance.nested_fleet_unavailable",
        "no report yet"
    );
    s.node_states
        .record(applied_report("dev", &settings, false), Utc::now());
    let (_, body) = create(&s, stage.clone()).await;
    assert_eq!(
        code(&body),
        "instance.nested_fleet_unavailable",
        "not applied"
    );
    s.node_states
        .record(applied_report("dev", &settings, true), Utc::now());
    // Offline node is refused even with an applied report.
    let (_, body) = create(&s, stage.clone()).await;
    assert_eq!(
        code(&body),
        "instance.nested_fleet_unavailable",
        "offline node refused"
    );

    // Online node with a report older than 75 s still counts as ready.
    crate::presence::test_seen("dev", "0.1.0", Utc::now())
        .await
        .unwrap();
    let quiet_at = Utc::now() - chrono::TimeDelta::minutes(10);
    let mut old_applied = applied_report("dev", &settings, true);
    old_applied.observed_at = quiet_at;
    s.node_states.record(old_applied, quiet_at);
    let (status, body) = create(&s, stage.clone()).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    assert_eq!(db::nested_fleets::instance(id).await.unwrap(), Some(true));
    // Staging clones no default, so it holds no seed.
    assert!(
        body["data"]["input"]["seed_instance_id"].is_null(),
        "{body}"
    );
    assert_eq!(
        idb::get(id).await.unwrap().unwrap().branch.as_deref(),
        Some("main")
    );
    let (status, body) = create(
        &s,
        json!({"project": "orbit", "node": "dev", "name": "other-base", "stage": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.default_candidate_exists");
}

/// An active, seeded development Instance of Project `slug` on node `dev`, a copy of `source` when given.
async fn seeded(slug: &str, name: &str, source: Option<i64>) -> i64 {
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
            root: None,
            domain: None,
            source_instance_id: source,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(i.id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    idb::set_seed(i.id, "seed-c1", "c1", Utc::now())
        .await
        .unwrap();
    i.id
}

#[laravel::test(app = crate::app::testing)]
async fn promote_refuses_unknown_and_plain_defaults_without_changes(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "orbit", "laravel-app").await;
    let id = seeded("orbit", "default", None).await;
    let before = idb::list(&idb::Filter::default(), 50).await.unwrap();
    let operations = crate::api::tests::operation_count().await;
    for (target, status, expected) in [
        (999999, StatusCode::NOT_FOUND, "not_found"),
        (id, StatusCode::CONFLICT, "instance.promote_unsupported"),
    ] {
        let (got, body) = promote(&s, target).await;
        assert_eq!(got, status, "{body}");
        assert_eq!(code(&body), expected);
        assert_eq!(
            idb::list(&idb::Filter::default(), 50).await.unwrap(),
            before
        );
        assert_eq!(db::nested_fleets::instance(id).await.unwrap(), None);
        assert_eq!(
            db::nested_fleets::previous_default(before[0].project_id)
                .await
                .unwrap(),
            None
        );
        assert_eq!(crate::api::tests::operation_count().await, operations);
        let (status, shown) = call(&s, Method::GET, &format!("{I}/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["previous_default"], false);
    }
}

/// Promotion swaps names in one step and keeps the replaced default, with its plain copies, for the rollback; only a
/// staged default or that replaced default is promoted, and a replaced default with copies is not destroyed.
#[laravel::test(app = crate::app::testing)]
async fn a_staged_default_is_promoted_and_the_previous_one_rolls_back(app: Application) {
    let s = state(&app).await;
    nodes().await;
    project(&s, "orbit", "laravel-app").await;
    let plain = seeded("orbit", "default", None).await;
    let copy = seeded("orbit", "feature", Some(plain)).await;
    let staged = seeded("orbit", "orbit-default", None).await;
    db::nested_fleets::mark(staged, true).await.unwrap();

    let (status, body) = promote(&s, copy).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.promote_unsupported");

    // The name the replaced default would take is another Instance's: refused, nothing renamed.
    let squatter = seeded("orbit", &format!("default-{plain}"), Some(plain)).await;
    let (status, body) = promote(&s, staged).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.promote_name_conflict");
    assert_eq!(idb::get(plain).await.unwrap().unwrap().name, "default");
    idb::delete(squatter).await.unwrap();

    let (status, body) = promote(&s, staged).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "default");
    assert_eq!(body["data"]["default"], true);
    assert_eq!(body["data"]["staged_default"], false);
    assert_eq!(body["data"]["nested"], true);
    let old = idb::get(plain).await.unwrap().unwrap();
    assert_eq!(old.name, format!("default-{plain}"));
    assert_eq!(
        idb::get(copy).await.unwrap().unwrap().source_instance_id,
        Some(plain)
    );
    assert_eq!(
        db::nested_fleets::instance(plain).await.unwrap(),
        None,
        "the old default stays plain"
    );

    // A retried create of `default` replays the promoted default as it is, without asking the node to be ready.
    let (status, body) = create(
        &s,
        json!({"project": "orbit", "node": "dev", "name": "default"}),
    )
    .await;
    assert!(status.is_success(), "{body}");
    assert_eq!(body["data"]["input"]["instance_id"], staged);
    assert_eq!(body["data"]["status"], "succeeded");
    assert!(body["data"]["input"]["seed_instance_id"].is_null());

    // Its plain copy still starts from it: the replaced default stays until the copy goes.
    let (status, body) = call(&s, Method::DELETE, &format!("{I}/{plain}"), None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.default_has_copies");

    // The rollback.
    let (status, body) = promote(&s, plain).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "default");
    assert_eq!(
        idb::get(staged).await.unwrap().unwrap().name,
        format!("default-{staged}")
    );
    assert_eq!(
        db::nested_fleets::previous_default(idb::get(plain).await.unwrap().unwrap().project_id)
            .await
            .unwrap(),
        Some(staged)
    );
}

async fn promote(s: &TestState, id: i64) -> (StatusCode, Value) {
    call(s, Method::POST, &format!("{I}/{id}/promote"), None).await
}

// ---- the default's seed and its copies ----

const SEED_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SEED_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// A running copy create of default `id`, as the copy's admission records it.
async fn running_copy(id: i64, copy: i64) -> db::Operation {
    crate::operations::record(
        "dev",
        crate::operations::instances::CREATE,
        json!({"instance_id": copy, "seed_instance_id": id}),
    )
    .await
    .unwrap()
}

async fn finish(op: &db::Operation) {
    let mut done = op.clone();
    done.status = db::Status::Failed;
    db::finish_operation(&done).await.unwrap();
}

/// A finished deploy row of the default, as `instance.deploy` records it.
async fn deployed(id: i64, commit: &str, succeeded: bool) -> i64 {
    use crate::db::deployments as ddb;
    let operation = uuid::Uuid::new_v4().to_string();
    let row = ddb::open(
        &ddb::Start {
            instance_id: id,
            operation: &operation,
            kind: ddb::kind::DEPLOY,
            origin: ddb::origin::AUTOMATIC,
            branch: Some("main"),
            commit: Some(commit),
            from_commit: Some(SEED_A),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let finish = ddb::Finish {
        succeeded,
        failed_step: (!succeeded).then(|| "steps".into()),
        error_code: (!succeeded).then(|| "deployment.step_failed".into()),
        ..ddb::Finish::default()
    };
    ddb::finish(&operation, &finish, Utc::now()).await.unwrap();
    row
}

async fn op_status(id: uuid::Uuid) -> db::Status {
    db::get_operation(id).await.unwrap().unwrap().status
}

fn op_id(body: &Value) -> uuid::Uuid {
    body["data"]["id"].as_str().unwrap().parse().unwrap()
}

/// A default with seed `SEED_A` on node `dev`.
async fn seeded_default() -> i64 {
    nodes().await;
    let id = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(id, &format!("seed-{SEED_A}"), SEED_A, Utc::now())
        .await
        .unwrap();
    id
}

/// Copies share the default's seed: each running copy create holds it, any number at once. An automatic deploy is
/// busy until the last copy ends; in the other direction a running deploy refuses copies.
#[laravel::test(app = crate::app::testing)]
async fn copies_hold_the_seed_in_parallel_and_an_automatic_deploy_waits_for_the_last(
    app: Application,
) {
    let s = state(&app).await;
    let id = seeded_default().await;
    idb::set_auto_deploy(id, true, 0, Utc::now()).await.unwrap();

    // A copy's admission names the seed it holds.
    let (st, body) = create(&s, json!({"project": "shop", "node": "dev", "name": "one"})).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["input"]["seed_instance_id"], id);
    settle(&s, &body["data"]).await;

    let first = running_copy(id, 901).await;
    let second = running_copy(id, 902).await;
    // A further copy is admitted beside them.
    let (st, body) = create(&s, json!({"project": "shop", "node": "dev", "name": "two"})).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;

    let auto = crate::operations::auto_deploy::admit(&s, id, SEED_B).await;
    assert_eq!(auto.unwrap_err().0, "operation.target_busy");
    finish(&first).await;
    let auto = crate::operations::auto_deploy::admit(&s, id, SEED_B).await;
    assert_eq!(
        auto.unwrap_err().0,
        "operation.target_busy",
        "one copy still holds the seed"
    );

    finish(&second).await;
    let op = crate::operations::auto_deploy::admit(&s, id, SEED_B)
        .await
        .expect("the last copy freed the seed");
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "three"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.default_seed_in_flight");
    assert_eq!(body["error"]["details"]["reason"], "refreshing");
    settle(&s, &serde_json::to_value(&op).unwrap()).await;
}

/// A manual deploy that only copies block is accepted `queued`: it holds the default, so later copies wait and other
/// deploys stay refused, and the worker's wake on each copy's end claims it once the last copy ends, exactly once.
#[laravel::test(app = crate::app::testing)]
async fn a_manual_deploy_queues_behind_copies_and_starts_when_the_last_ends(app: Application) {
    let s = state(&app).await;
    let id = seeded_default().await;
    let first = running_copy(id, 901).await;
    let second = running_copy(id, 902).await;

    let url = format!("{I}/{id}/deploy");
    let (st, body) = call(&s, Method::POST, &url, Some(json!({"commit": SEED_B}))).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["status"], "queued");
    assert_eq!(body["data"]["input"]["waits_for_seed"], true);
    let queued = op_id(&body);

    // Later copies wait for it; another deploy and the policy are refused as before.
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "later"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "refreshing");
    let (st, body) = call(&s, Method::POST, &url, None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "operation.target_busy");
    idb::set_auto_deploy(id, true, 0, Utc::now()).await.unwrap();
    let auto = crate::operations::auto_deploy::admit(&s, id, SEED_B).await;
    assert_eq!(auto.unwrap_err().0, "operation.target_busy");

    let wake = crate::operations::auto_deploy::AutoDeployWake::default();
    let copy_ended = |wake: &crate::operations::auto_deploy::AutoDeployWake| {
        wake.instance(
            id,
            orbit_hub_core::state::AutoDeployWakeReason::OperationFinished,
        );
    };
    finish(&first).await;
    copy_ended(&wake);
    assert!(wake.run_notified(&s).await);
    assert_eq!(
        op_status(queued).await,
        db::Status::Queued,
        "a copy still holds the seed"
    );

    finish(&second).await;
    copy_ended(&wake);
    copy_ended(&wake);
    assert!(wake.run_notified(&s).await);
    // Claimed once: it runs (and fails at the absent node), never twice.
    settle(&s, &json!({"id": queued.to_string()})).await;
    assert_eq!(op_status(queued).await, db::Status::Failed);
    let rows = crate::db::deployments::for_instance(id).await.unwrap();
    assert_eq!(rows.len(), 1, "one deploy ran");
    assert_eq!(rows[0].origin, crate::db::deployments::origin::MANUAL);
    // Its failure now holds copies, with or without automatic deployment.
    idb::set_auto_deploy(id, false, 0, Utc::now())
        .await
        .unwrap();
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "after"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "refresh_failed");
}

/// Production deploys never queue behind copies; a default's deploy with another holder is still refused.
#[laravel::test(app = crate::app::testing)]
async fn only_a_default_deploy_blocked_by_copies_alone_queues(app: Application) {
    let s = state(&app).await;
    let id = seeded_default().await;
    let _copy = running_copy(id, 901).await;
    let other = crate::operations::record(
        "dev",
        orbit_hub_core::operations::kinds::INSTANCE_SLEEP,
        json!({"instance_id": id}),
    )
    .await
    .unwrap();
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "operation.target_busy");
    assert!(db::queued_deploy(id).await.unwrap().is_none());
    finish(&other).await;
}

/// After a Hub restart a deploy queued behind copies stays queued while the resumed copies hold the seed again,
/// and the worker's startup pass claims it once they end.
#[laravel::test(app = crate::app::testing)]
async fn a_queued_deploy_survives_a_restart_behind_resumed_copies(app: Application) {
    let s = state(&app).await;
    let id = seeded_default().await;
    let copy = running_copy(id, 901).await;
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let queued = op_id(&body);

    // A new process: the lock map is empty until resume.
    s.locks.release(copy.id);
    s.locks.release(queued);
    assert!(!crate::operations::instances::seed_held(&s, id));
    fn copies_wait(_: &crate::AppState, op: &db::Operation) -> Option<crate::operations::Resumed> {
        (op.kind == crate::operations::instances::CREATE).then(|| {
            let job: crate::operations::Job = Box::pin(std::future::pending());
            job.into()
        })
    }
    crate::operations::resume(&s, copies_wait).await.unwrap();
    assert_eq!(op_status(queued).await, db::Status::Queued);
    assert!(crate::operations::instances::seed_held(&s, id));
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "later"}),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CONFLICT,
        "the queued deploy holds the default again: {body}"
    );

    let wake = crate::operations::auto_deploy::AutoDeployWake::default();
    wake.all();
    assert!(wake.run_notified(&s).await);
    assert_eq!(op_status(queued).await, db::Status::Queued);
    finish(&copy).await;
    wake.all();
    assert!(wake.run_notified(&s).await);
    settle(&s, &json!({"id": queued.to_string()})).await;
    assert_ne!(op_status(queued).await, db::Status::Queued);
}

/// Copies wait after a failed refresh until a deploy of the default succeeds, whether or not automatic deployment is
/// on and however it is toggled; while the policy is still bringing the seed up to the branch, they wait too.
#[laravel::test(app = crate::app::testing)]
async fn copies_wait_after_a_failed_refresh_and_while_catching_up(app: Application) {
    let s = state(&app).await;
    let id = seeded_default().await;
    let failed = deployed(id, SEED_B, false).await;
    let copy = |name: &'static str| {
        let s = &s;
        async move { create(s, json!({"project": "shop", "node": "dev", "name": name})).await }
    };
    let refused = |body: &Value| {
        assert_eq!(code(body), "instance.default_seed_in_flight", "{body}");
        let details = &body["error"]["details"];
        assert_eq!(details["reason"], "refresh_failed");
        assert_eq!(details["deployment_id"], failed);
        assert_eq!(details["commit"], SEED_B);
        assert_eq!(details["error_code"], "deployment.step_failed");
        assert_eq!(details["seed_commit"], SEED_A, "the previous seed stays");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("/api/v1/instances/{id}/deploy")),
            "{message}"
        );
    };
    let (st, body) = copy("off").await;
    assert_eq!(st, StatusCode::CONFLICT);
    refused(&body);
    // Toggling automatic deployment does not clear the failure.
    let last = crate::db::deployments::last_id(id).await.unwrap();
    idb::set_auto_deploy(id, true, last, Utc::now())
        .await
        .unwrap();
    refused(&copy("enabled").await.1);
    idb::set_auto_deploy(id, false, last, Utc::now())
        .await
        .unwrap();
    refused(&copy("disabled").await.1);

    // A succeeded deploy recovers; the tick's state decides whether the seed is still behind.
    deployed(id, SEED_B, true).await;
    idb::set_seed(id, &format!("seed-{SEED_B}"), SEED_B, Utc::now())
        .await
        .unwrap();
    idb::set_auto_deploy(id, true, last, Utc::now())
        .await
        .unwrap();
    for (last, waits) in [
        (json!({"result": "deploying", "commit": SEED_B}), true),
        (json!({"result": "started", "commit": SEED_A}), true),
        (json!({"result": "busy", "commit": SEED_A}), true),
        (json!({"result": "busy", "commit": SEED_B}), false),
        (json!({"result": "busy", "commit": null}), false),
        (json!({"result": "gate_pending", "commit": SEED_A}), false),
        (json!({"result": "up_to_date", "commit": SEED_B}), false),
        (json!({"result": "failed", "commit": null}), false),
    ] {
        idb::set_auto_deploy_state(id, &last, false).await.unwrap();
        let (st, body) = copy("catch-up").await;
        if waits {
            assert_eq!(st, StatusCode::CONFLICT, "{last}: {body}");
            assert_eq!(body["error"]["details"]["reason"], "catching_up", "{last}");
        } else {
            assert_eq!(st, StatusCode::ACCEPTED, "{last}: {body}");
            settle(&s, &body["data"]).await;
        }
    }
    // Catching up is the policy's alone: with it off, the same state admits copies.
    idb::set_auto_deploy_state(id, &json!({"result": "deploying", "commit": SEED_B}), false)
        .await
        .unwrap();
    idb::set_auto_deploy(id, false, 0, Utc::now())
        .await
        .unwrap();
    let (st, body) = copy("catch-up").await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;
}

fn github_app() -> Application {
    crate::app::testing_with(|s| s.github_api = "https://api.github.test".into())
}

/// Back-to-back merges under automatic deployment: a tick that finds a newer head while copies hold the seed records
/// `busy`, so new copies wait (`catching_up`); the tick that finds the seed at the head clears the wait without another
/// deploy.
#[laravel::test(app = github_app)]
async fn automatic_catch_up_holds_copies_until_a_tick_finds_the_seed_current(app: Application) {
    use crate::operations::auto_deploy::tick_one_at;
    use laravel::http::client;

    let s = state(&app).await;
    let id = seeded_default().await;
    orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
    let _http = client::fake()
        .with(
            "api.github.test/repos/a/shop/installation",
            json!({"id": 8}),
        )
        .with(
            "api.github.test/app/installations/8/access_tokens",
            json!({"token": "ghs_contents", "expires_at": (Utc::now() + chrono::Duration::minutes(59)).to_rfc3339(),
                "permissions": {"contents": "read", "metadata": "read"}}),
        )
        .with(
            "api.github.test/repos/a/shop/git/ref/heads/main",
            client::sequence()
                .push(json!({"object": {"sha": SEED_B, "type": "commit"}}))
                .push(json!({"object": {"sha": SEED_A, "type": "commit"}})),
        )
        .prevent_stray_requests();
    idb::set_auto_deploy(id, true, 0, Utc::now()).await.unwrap();
    let copy = running_copy(id, 901).await;

    let tick = async || {
        let i = idb::get(id).await.unwrap().unwrap();
        tick_one_at(&s, &i, Utc::now()).await.unwrap();
        idb::get(id)
            .await
            .unwrap()
            .unwrap()
            .auto_deploy
            .state
            .unwrap()
    };
    let last = tick().await;
    assert_eq!(last["result"], "busy", "{last}");
    assert_eq!(last["commit"], SEED_B);
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "later"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["details"]["reason"], "catching_up");

    // The merge was reverted: the head is the seed's commit again, and nothing deploys.
    finish(&copy).await;
    let last = tick().await;
    assert_eq!(last["result"], "up_to_date", "{last}");
    assert!(
        crate::db::deployments::for_instance(id)
            .await
            .unwrap()
            .is_empty()
    );
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "later"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    settle(&s, &body["data"]).await;
}

static WOKEN: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());

fn wake_recording_app() -> Application {
    crate::app::testing_with(|s| {
        s.hooks.wake_auto_deploy = Some(|id, _| {
            WOKEN.lock().unwrap().push(id);
            Box::pin(async {})
        });
    })
}

/// A copy's end wakes its default's automatic deployment, so a deploy refused as busy starts without waiting for a
/// timer.
#[laravel::test(app = wake_recording_app)]
async fn a_finished_copy_wakes_its_defaults_automatic_deployment(_app: Application) {
    db::insert_node("dev", "h", &[], Utc::now()).await.unwrap();
    let op = running_copy(41, 902).await;
    finish(&op).await;
    let woken = WOKEN.lock().unwrap().clone();
    assert!(woken.contains(&41) && woken.contains(&902), "{woken:?}");
}

/// A promotion never moves a copy's seed hold or bypasses the default's protection: while copies hold the default's seed
/// and a manual deploy waits behind them, neither the default nor the staged default is promoted past it; once
/// promoted, a retried create of a copy recorded before still clones and holds the replaced default (now
/// `default-<id>`), stays plain, and leaves the new default's seed free.
#[laravel::test(app = crate::app::testing)]
async fn a_promotion_keeps_each_copys_recorded_source_and_hold(app: Application) {
    let s = state(&app).await;
    let id = seeded_default().await;
    let p = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap();
    let staged = seeded("shop", "shop-base", None).await;
    assert_eq!(p.default_branch.as_deref(), Some("main"));
    db::nested_fleets::mark(staged, true).await.unwrap();
    let copy = seeded("shop", "feature", Some(id)).await;
    idb::set_status(copy, status::FAILED, Utc::now())
        .await
        .unwrap();

    let holding = running_copy(id, 901).await;
    let (st, body) = call(&s, Method::POST, &format!("{I}/{id}/deploy"), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["input"]["waits_for_seed"], true);
    let queued = op_id(&body);
    let (st, body) = promote(&s, staged).await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "operation.target_busy");
    assert_eq!(idb::get(id).await.unwrap().unwrap().name, "default");

    finish(&holding).await;
    crate::operations::auto_deploy::start_seed_waiting_deploy(&s, id)
        .await
        .unwrap();
    settle(&s, &json!({"id": queued.to_string()})).await;
    let (st, body) = promote(&s, staged).await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "feature", "branch": "main"}),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["input"]["seed_instance_id"], id);
    assert_eq!(
        idb::get(copy).await.unwrap().unwrap().source_instance_id,
        Some(id)
    );
    assert_eq!(db::nested_fleets::instance(copy).await.unwrap(), None);
    assert!(crate::operations::instances::seed_held(&s, id));
    assert!(!crate::operations::instances::seed_held(&s, staged));
}

// ---- a restricted copy across a promotion ----

/// The name the tasks extension reserved for one start's copy.
const TASK_COPY: &str = "task-7-0123456789abcdef0123456789abcdef";

/// An agent that makes each create with the branch it was sent and a container and Conn environment of its own.
fn branch_agent() -> Application {
    crate::app::testing_with(|s| {
        with_agent(s, |kind, params| {
            Ok(if kind == orbit_proto::action::INSTANCE_CREATE {
                let id = params["instance_id"].as_i64().unwrap();
                json!({"container": format!("instance-{id}"), "address": "10.253.0.31",
                    "branch": params["branch"], "commit": SEED_A,
                    "conn": {"environment_id": format!("env-{id}")}, "started": [], "phases": {}})
            } else {
                json!({"steps": []})
            })
        });
    })
}

/// The tasks extension's restricted clone of `name` in Project `project`, as each Linux start sends it.
fn restricted(project: i64, name: &str) -> orbit_extension::RestrictedClone {
    orbit_extension::RestrictedClone {
        project,
        name: name.into(),
        files: vec![orbit_proto::instance::AgentHomeFile {
            path: ".orbit/receipt/SKILL.md".into(),
            content: "receipt".into(),
            executable: false,
        }],
        runner: None,
        preview: false,
        elsewhere: None,
    }
}

async fn instances() -> i64 {
    db::sql("SELECT COUNT(*) FROM instances")
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// The `instance.create` orders the agent carried out for Instance `id`.
fn create_orders(s: &TestState, id: i64) -> usize {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .iter()
        .filter(|r| r.kind == orbit_proto::action::INSTANCE_CREATE && r.params["instance_id"] == id)
        .count()
}

/// Project `shop`'s default on node `dev` with seed `SEED_A` and no `root`, and an active, seeded Instance `name` of
/// the Project on `node` with `root: "public"`, staged to become the default. Answers the Project, the default and the
/// staged default.
async fn default_and_staged(s: &TestState, name: &str, node: &str) -> (i64, i64, i64) {
    online_dev(s).await;
    let old = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    idb::set_seed(old, &format!("seed-{SEED_A}"), SEED_A, Utc::now())
        .await
        .unwrap();
    let project = idb::get(old).await.unwrap().unwrap().project_id;
    let staged = idb::insert(
        &idb::NewInstance {
            project_id: project,
            node: node.into(),
            worker_node: None,
            name: name.into(),
            branch: Some("main".into()),
            root: Some("public".into()),
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id;
    idb::set_status(staged, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    idb::set_seed(staged, &format!("seed-{SEED_B}"), SEED_B, Utc::now())
        .await
        .unwrap();
    db::nested_fleets::mark(staged, true).await.unwrap();
    (project, old, staged)
}

/// A restricted copy that core created before a promotion keeps its recorded placement when its start is sent again
/// (Hub restarted before the task recorded the copy): the retry replays the succeeded create of the same Instance on
/// its node, from its source, with its `root`, and sends no second create order.
#[laravel::test(app = branch_agent)]
async fn restricted_clone_replays_after_default_promotion(app: Application) {
    let s = state(&app).await;
    let (project, old, staged) = default_and_staged(&s, "shop-base", "dev").await;

    let (id, created) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, TASK_COPY),
    )
    .await
    .unwrap();
    settle(&s, &json!({"id": created.id.to_string()})).await;
    let created = db::get_operation(created.id).await.unwrap().unwrap();
    assert_eq!(created.status, db::Status::Succeeded, "{created:?}");
    let copy = idb::get(id).await.unwrap().unwrap();
    assert_eq!(copy.status, status::ACTIVE);
    assert_eq!(copy.root, None, "the copy records its default's root");
    assert_eq!(copy.source_instance_id, Some(old));
    assert_eq!(copy.branch.as_deref(), Some(TASK_COPY));
    assert_eq!(create_orders(&s, id), 1);

    let (st, body) = promote(&s, staged).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let default = idb::by_name(project, "default").await.unwrap().unwrap();
    assert_eq!(default.id, staged);
    assert_eq!(default.node, copy.node, "a same-node promotion");
    assert_eq!(default.root.as_deref(), Some("public"));
    assert_ne!(
        default.root, copy.root,
        "the promotion changed the default's root"
    );

    let (again, replayed) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(project, TASK_COPY),
    )
    .await
    .unwrap_or_else(|e| panic!("the retry was refused: {}: {}", e.code, e.message));
    assert_eq!(again, id);
    assert_eq!(replayed.id, created.id, "the succeeded create replays");
    assert_eq!(replayed.status, db::Status::Succeeded);
    assert_eq!(
        replayed.input, created.input,
        "its receipt files and source stay"
    );
    assert_eq!(create_orders(&s, id), 1, "no second create order");
    let kept = idb::get(id).await.unwrap().unwrap();
    assert_eq!(
        (
            kept.node.as_str(),
            kept.root.as_deref(),
            kept.source_instance_id
        ),
        ("dev", None, Some(old))
    );
    assert_eq!(kept.branch.as_deref(), Some(TASK_COPY));
    assert_eq!(
        kept.container.as_deref(),
        Some(format!("instance-{id}").as_str())
    );
    assert_eq!(
        crate::db::conn::get(id)
            .await
            .unwrap()
            .unwrap()
            .environment_id,
        Some(format!("env-{id}"))
    );
    assert!(idb::restricted_guest(id).await.unwrap());
    assert_eq!(
        db::latest_instance_operation(id, crate::operations::instances::CREATE)
            .await
            .unwrap()
            .map(|op| op.id),
        Some(created.id)
    );
}

/// Across a promotion to another node a restricted retry still follows only its own record: an unrestricted Instance,
/// another branch or a destroying copy under the name stays refused, another Project's copy is never found, ordinary
/// retries keep their placement checks, running and failed creates follow the usual retry rules on their recorded
/// placement, and a start first requested after the promotion copies the new default.
#[laravel::test(app = branch_agent)]
async fn a_restricted_retry_after_promotion_matches_only_its_own_record(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev2", "10.44.0.7", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev2", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("dev2", &agent.seal_key("dev2"))
        .await
        .unwrap();
    crate::presence::test_seen("dev2", "0.1.0", Utc::now())
        .await
        .unwrap();
    // The promoted default is nested, so its new copies need a node that hosts them.
    let settings = orbit_proto::RoleSettings {
        nested_fleet: Some(true),
        ..orbit_proto::RoleSettings::default()
    };
    db::node_settings::set_settings("dev2", &settings)
        .await
        .unwrap();
    s.node_states
        .record(applied_report("dev2", &settings, true), Utc::now());
    let (pid, old, staged) = default_and_staged(&s, "shop-base", "dev2").await;
    let mut copies = Vec::new();
    for name in [
        "task-1-public",
        "task-2-branch",
        "task-3-gone",
        "task-4-running",
        "task-5-failed",
    ] {
        let (id, op) = if name == "task-1-public" {
            let (st, body) =
                create(&s, json!({"project": "shop", "node": "dev", "name": name})).await;
            assert_eq!(st, StatusCode::ACCEPTED, "{body}");
            (
                body["data"]["input"]["instance_id"].as_i64().unwrap(),
                op_id(&body),
            )
        } else {
            let (id, op) =
                super::clone_restricted(&s, idb::RestrictedGuestOwner::Task, restricted(pid, name))
                    .await
                    .unwrap();
            (id, op.id)
        };
        settle(&s, &json!({"id": op.to_string()})).await;
        assert_eq!(op_status(op).await, db::Status::Succeeded);
        assert_eq!(idb::get(id).await.unwrap().unwrap().root, None);
        copies.push(id);
    }
    let [public, branch, gone, running, failed] = copies[..] else {
        unreachable!()
    };
    let (st, body) = promote(&s, staged).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let default = idb::by_name(pid, "default").await.unwrap().unwrap();
    assert_eq!(
        (default.node.as_str(), default.root.as_deref()),
        ("dev2", Some("public"))
    );
    let before = instances().await;

    // An ordinary retry keeps its placement checks: another root is refused, its own replays.
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "task-1-public", "root": "public"}),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(code(&body), "instance.placement_conflict");
    let (st, body) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "task-1-public"}),
    )
    .await;
    assert!(st.is_success(), "{body}");
    assert_eq!(body["data"]["input"]["instance_id"], public);
    // A restricted clone never takes an unrestricted Instance over, and never moves to the new default.
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-1-public"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.placement_conflict");

    // A copy whose recorded branch is not its name keeps its refusal.
    db::sql("UPDATE instances SET branch = 'other' WHERE id = ?1")
        .unwrap()
        .bind(branch)
        .statement()
        .await
        .unwrap();
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-2-branch"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.placement_conflict");

    idb::set_status(gone, status::DESTROYING, Utc::now())
        .await
        .unwrap();
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-3-gone"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.removal_conflict");

    // Another Project's start under the same name finds nothing of this Project.
    project(&s, "other", "laravel-app").await;
    let other = crate::db::projects::get_project("other")
        .await
        .unwrap()
        .unwrap();
    let refused = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(other.id, "task-4-running"),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "instance.default_missing");
    assert!(
        !refused.message.contains("task-4-running"),
        "{}",
        refused.message
    );
    assert_eq!(instances().await, before);

    // A running create replays; a failed create runs again on the same Instance, from its recorded source and node.
    idb::set_status(running, status::CREATING, Utc::now())
        .await
        .unwrap();
    let in_flight = running_copy(old, running).await;
    let (id, op) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-4-running"),
    )
    .await
    .unwrap();
    assert_eq!((id, op.id), (running, in_flight.id));
    finish(&in_flight).await;
    idb::set_status(failed, status::FAILED, Utc::now())
        .await
        .unwrap();
    let (id, op) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-5-failed"),
    )
    .await
    .unwrap();
    assert_eq!(id, failed);
    assert_eq!(
        (op.node.as_str(), &op.input["seed_instance_id"]),
        ("dev", &json!(old))
    );
    settle(&s, &json!({"id": op.id.to_string()})).await;
    assert_eq!(op_status(op.id).await, db::Status::Succeeded);
    assert_eq!(create_orders(&s, failed), 2, "the failed create ran again");
    assert_eq!(instances().await, before);

    // A start first requested after the promotion copies the new default.
    let (id, op) = super::clone_restricted(
        &s,
        idb::RestrictedGuestOwner::Task,
        restricted(pid, "task-6-fresh"),
    )
    .await
    .unwrap();
    let fresh = idb::get(id).await.unwrap().unwrap();
    assert_eq!(
        (
            fresh.node.as_str(),
            fresh.root.as_deref(),
            fresh.source_instance_id
        ),
        ("dev2", Some("public"), Some(staged))
    );
    assert_eq!(op.input["seed_instance_id"], staged);
    assert_eq!(db::nested_fleets::instance(id).await.unwrap(), Some(false));
    settle(&s, &json!({"id": op.id.to_string()})).await;
    assert_eq!(op_status(op.id).await, db::Status::Succeeded);
}

#[laravel::test(app = crate::app::testing)]
async fn instance_list_and_show_expose_is_task_and_purpose(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("dev", "10.44.0.5", &["app-dev".into()], now)
        .await
        .unwrap();
    project(&s, "shop", "laravel-app").await;
    let pid = crate::db::projects::get_project("shop")
        .await
        .unwrap()
        .unwrap()
        .id;

    let make = |name: &str, source: Option<i64>| {
        let name = name.to_owned();
        async move {
            let i = idb::insert(
                &idb::NewInstance {
                    project_id: pid,
                    node: "dev".into(),
                    worker_node: None,
                    name: name.clone(),
                    branch: Some(name),
                    root: None,
                    domain: None,
                    source_instance_id: source,
                    environment: serde_json::Map::new(),
                },
                now,
            )
            .await
            .unwrap();
            idb::set_status(i.id, status::ACTIVE, now).await.unwrap();
            i.id
        }
    };

    let default_id = make("default", None).await;
    let staged_id = make("staged-default", None).await;
    db::nested_fleets::mark(staged_id, true).await.unwrap();
    let feature_id = make("feat-ui", Some(default_id)).await;
    let task_id = make("task-42-fix", Some(default_id)).await;
    idb::restrict_guest(task_id, idb::RestrictedGuestOwner::Task)
        .await
        .unwrap();
    let run_id = make("sched-42", Some(default_id)).await;
    idb::restrict_guest(run_id, idb::RestrictedGuestOwner::ScheduleRun)
        .await
        .unwrap();
    // The name says nothing: a caller's restricted Instance is a feature Instance.
    let caller_id = make("task-demo", Some(default_id)).await;
    idb::restrict_guest(caller_id, idb::RestrictedGuestOwner::Caller)
        .await
        .unwrap();
    let prod_id = make("production", None).await;
    idb::set_production(prod_id, default_id, "main", &"a".repeat(40), now)
        .await
        .unwrap();

    // Also verify a replaced default (`previous_default`) stays `purpose: "default"`, `is_task: false`.
    let prev_id = make("default-old", None).await;
    db::nested_fleets::promote(pid, staged_id, Some(default_id), now)
        .await
        .unwrap();
    // Clean up unused prev_id to keep exact expected set.
    idb::delete(prev_id).await.unwrap();

    let expected: [(i64, bool, &str); 7] = [
        (staged_id, false, "default"),
        (default_id, false, "default"),
        (feature_id, false, "feature"),
        (task_id, true, "task"),
        (run_id, true, "task"),
        (caller_id, false, "feature"),
        (prod_id, false, "production"),
    ];

    for (id, want_task, want_purpose) in expected {
        let (st, body) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
        assert_eq!(st, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["is_task"], json!(want_task), "id={id}: {body}");
        assert_eq!(
            body["data"]["purpose"],
            json!(want_purpose),
            "id={id}: {body}"
        );
    }

    let (st, list_body) = call(&s, Method::GET, "/api/v1/instances?project=shop", None).await;
    assert_eq!(st, StatusCode::OK, "{list_body}");
    let items = list_body["data"].as_array().unwrap();
    assert_eq!(items.len(), expected.len());
    for (id, want_task, want_purpose) in expected {
        let item = items
            .iter()
            .find(|v| v["id"].as_i64() == Some(id))
            .expect("listed instance");
        assert_eq!(item["is_task"], json!(want_task), "list id={id}: {item}");
        assert_eq!(item["purpose"], json!(want_purpose), "list id={id}: {item}");
    }
}

mod replication;

#[laravel::test(app = crate::app::testing)]
async fn show_and_list_expose_the_vm_observations_ip_and_remote_control(app: Application) {
    let s = state(&app).await;
    nodes().await;
    let linked = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let never = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
    idb::set_vm_observation(linked, Some("192.168.64.5"), "ready", Utc::now())
        .await
        .unwrap();

    let (st, body) = call(&s, Method::GET, &format!("{I}/{linked}"), None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["ip"], "192.168.64.5");
    assert_eq!(body["data"]["remote_control"], "ready");
    // An Instance whose link never opened shows neither.
    let (st, body) = call(&s, Method::GET, &format!("{I}/{never}"), None).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["ip"], Value::Null);
    assert_eq!(body["data"]["remote_control"], Value::Null);

    let (st, list) = call(&s, Method::GET, &format!("{I}?node=dev"), None).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    let item = |id: i64| {
        list["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["id"] == id)
            .cloned()
            .unwrap()
    };
    assert_eq!(item(linked)["ip"], "192.168.64.5");
    assert_eq!(item(linked)["remote_control"], "ready");
    assert_eq!(item(never)["ip"], Value::Null);
    assert!(
        item(never)
            .as_object()
            .unwrap()
            .contains_key("remote_control")
    );
}
