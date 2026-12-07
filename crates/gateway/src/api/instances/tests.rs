//! Instance and setup step handler tests against an in-memory database. NATS is not running, so the create and
//! destroy Operations fail at the node; the local run covers the agent paths.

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

async fn project(s: &TestState, slug: &str, kind: &str) {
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
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("dev", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    db::insert_node("db", "h", &["database".into()], Utc::now())
        .await
        .unwrap();
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, I, Some(body)).await
}

/// Records Project `slug` of `kind` with an Instance on `node` in `status`, as a finished create leaves it, with the
/// container address 10.253.0.20. Answers its id.
pub(crate) async fn instance_on(node: &str, slug: &str, kind: &str, status: &str) -> i64 {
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
    };
    let p = crate::db::projects::insert_project(&f, Utc::now())
        .await
        .unwrap();
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p.id,
            node: node.into(),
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
pub(crate) async fn settle(s: &TestState, op: &Value) {
    let id = op["id"].as_str().unwrap();
    for _ in 0..100 {
        let (_, body) = call(s, Method::GET, &format!("/api/v1/operations/{id}"), None).await;
        if body["data"]["status"] != "running" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("operation {id} did not end");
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
    assert!(!shown.to_string().contains(key));

    let (_, listed) = call(&s, Method::GET, &format!("{I}?project=shop"), None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);
    assert!(!listed.to_string().contains(key));

    let (status, again) = create(
        &s,
        json!({"project": "shop", "node": "dev", "name": "default"}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&again), "instance.exists");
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
    // 240 + 200 + 200 > 540 refuses, unless a rebalance makes room.
    let (status, _) = call(
        &s,
        Method::POST,
        url,
        Some(json!({"name": "seed", "command": "x", "timeout_seconds": 200})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, body) = call(
        &s,
        Method::POST,
        url,
        Some(
            json!({"name": "seed", "command": "x", "timeout_seconds": 100,
        "rebalance": [{"name": "migrate", "timeout_seconds": 100}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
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
        created_at: Utc::now(),
        updated_at: Utc::now(),
    };
    assert_eq!(resolve_name(&p, "trunk"), "default");
    assert_eq!(resolve_name(&p, "default"), "default");
    assert_eq!(resolve_name(&p, "x"), "x");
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
    assert_eq!(code(&body), "route.target_conflict");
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
