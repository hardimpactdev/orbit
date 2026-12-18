//! `project:destination:resolve` over HTTP against the Project routes and an in-memory database: the checkout and paths
//! under it, the same path on two environments, every miss, the Instance's own access rule, and no side effects. The
//! admission middleware, MCP and Activity are proven through the Gateway's full router in `orbit-gateway`
//! (`destination_tests.rs`).

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{GatewayRequests, instance_on, operation_count};
use crate::db::{
    self, conn as cdb,
    instances::{self as idb, power, status},
};

const PEER_IP: [u8; 4] = [10, 44, 0, 21];
const PEER: &str = "peer";

fn uri(environment: &str, path: &str) -> String {
    format!("/api/v1/project-destinations/resolve?environment_id={environment}&path={path}")
}

async fn get(app: &Application, uri: &str, ip: Option<[u8; 4]>) -> (StatusCode, Value) {
    let mut request = app.get(uri);
    if let Some(ip) = ip {
        request = request.with_ip(ip);
    }
    let response = request.await;
    let text = response.text();
    (
        response.status(),
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("JSON body: {text}")),
    )
}

async fn fleet() {
    orbit_gateway_test_support::record_serving().await;
    for (node, host) in [
        ("dev", "10.0.0.9"),
        ("work", "10.0.0.10"),
        ("other", "10.0.0.11"),
    ] {
        db::insert_node(node, host, &["app-dev".into()], Utc::now())
            .await
            .unwrap();
    }
}

/// An Instance of Project `slug` on `node` in `state`, whose Conn environment reported `environment`. The fixture
/// Project's root is `public`.
async fn held(node: &str, slug: &str, state: &str, environment: &str) -> i64 {
    let id = instance_on(node, slug, "laravel-app", state).await;
    cdb::reserve(id, node, "10.0.0.9", (7000, 7999), Utc::now())
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(id, environment, Utc::now())
        .await
        .unwrap();
    id
}

async fn project_id(slug: &str) -> i64 {
    db::projects::get_project(slug).await.unwrap().unwrap().id
}

async fn project_count() -> i64 {
    db::sql("SELECT COUNT(*) FROM projects")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap()
        .try_get(0)
        .unwrap()
}

async fn peer(grants: &[&str]) {
    assert!(
        db::access::insert_operator_node(PEER, "10.44.0.21", "macos", Utc::now())
            .await
            .unwrap()
    );
    for grant in grants {
        assert!(
            db::access::add_grant(PEER, grant, Utc::now())
                .await
                .unwrap()
        );
    }
}

fn answer(project_id: i64, slug: &str, instance_id: i64, root: Option<&str>) -> Value {
    json!({"data": {
        "project_id": project_id,
        "project_slug": slug,
        "instance_id": instance_id,
        "effective_root": root,
    }})
}

/// The checkout itself and the effective root under it resolve to the Project and Instance, and nothing else.
#[laravel::test(app = crate::app::testing)]
async fn the_checkout_and_the_effective_root_resolve(app: Application) {
    fleet().await;
    let id = held("dev", "ludix", status::ACTIVE, "env-ludix").await;
    let expected = answer(project_id("ludix").await, "ludix", id, Some("public"));
    for path in [
        "/srv/workspace",
        "/srv/workspace/",
        "//srv//workspace",
        "/srv/workspace/public",
        "/srv/workspace/public/index.php",
        "/srv/workspace/app/Models",
    ] {
        let (code, body) = get(&app, &uri("env-ludix", path), None).await;
        assert_eq!((code, &body), (StatusCode::OK, &expected), "{path}");
    }
    // The Instance's own root overrides the Project's.
    db::sql("UPDATE instances SET root = 'web' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    let (code, body) = get(&app, &uri("env-ludix", "/srv/workspace/web/app.js"), None).await;
    assert_eq!(
        (code, body),
        (
            StatusCode::OK,
            answer(project_id("ludix").await, "ludix", id, Some("web"))
        )
    );
    // Neither sets a root.
    db::sql("UPDATE instances SET root = NULL WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    db::sql("UPDATE projects SET root = NULL WHERE slug = 'ludix'")
        .unwrap()
        .update()
        .await
        .unwrap();
    let (code, body) = get(&app, &uri("env-ludix", "/srv/workspace"), None).await;
    assert_eq!(
        (code, body),
        (
            StatusCode::OK,
            answer(project_id("ludix").await, "ludix", id, None)
        )
    );
}

/// The same `/srv/workspace/...` path resolves on each environment to that environment's own Project and Instance.
#[laravel::test(app = crate::app::testing)]
async fn the_same_path_on_two_environments_resolves_to_each_project(app: Application) {
    fleet().await;
    let first = held("dev", "alpha", status::ACTIVE, "env-a").await;
    let second = held("other", "beta", status::ACTIVE, "env-b").await;
    let path = "/srv/workspace/app/Models";
    let (code, body) = get(&app, &uri("env-a", path), None).await;
    assert_eq!(
        (code, body),
        (
            StatusCode::OK,
            answer(project_id("alpha").await, "alpha", first, Some("public"))
        )
    );
    let (code, body) = get(&app, &uri("env-b", path), None).await;
    assert_eq!(
        (code, body),
        (
            StatusCode::OK,
            answer(project_id("beta").await, "beta", second, Some("public"))
        )
    );
}

/// No match, an unsafe path, an unknown environment and an Instance that is not active all answer the same 404, never
/// name the environment or path, and create nothing.
#[laravel::test(app = crate::app::testing)]
async fn every_miss_answers_the_same_not_found_and_creates_nothing(app: Application) {
    fleet().await;
    held("dev", "ludix", status::ACTIVE, "env-ludix").await;
    for state in [status::CREATING, status::FAILED, status::DESTROYING] {
        held("dev", &format!("i{state}"), state, &format!("env-{state}")).await;
    }
    // An Instance whose server has not reported an environment ID yet.
    let quiet = instance_on("dev", "quiet", "laravel-app", status::ACTIVE).await;
    cdb::reserve(quiet, "dev", "10.0.0.9", (7000, 7999), Utc::now())
        .await
        .unwrap()
        .unwrap();
    let projects = project_count().await;
    let (_, absent) = get(&app, &uri("env-absent", "/srv/workspace"), None).await;
    let mut cases = vec![
        // Outside the checkout.
        uri("env-ludix", "/srv/workspace-secret"),
        uri("env-ludix", "/srv/workspaces/app"),
        uri("env-ludix", "/srv"),
        uri("env-ludix", "/home/secret/srv/workspace"),
        // Unsafe: relative, traversal, a NUL byte.
        uri("env-ludix", "srv/workspace/app"),
        uri("env-ludix", "/srv/workspace/../secret"),
        uri("env-ludix", "/srv/workspace/%2E%2E/secret"),
        uri("env-ludix", "/srv/workspace/./app"),
        uri("env-ludix", "/srv/workspace/secret%00"),
        // Unknown environments, and an environment ID matched only exactly.
        uri("env-secret", "/srv/workspace"),
        uri("ENV-LUDIX", "/srv/workspace"),
        uri("env-ludix%20", "/srv/workspace"),
        uri("env-ludi", "/srv/workspace"),
    ];
    for state in [status::CREATING, status::FAILED, status::DESTROYING] {
        cases.push(uri(&format!("env-{state}"), "/srv/workspace"));
    }
    for case in &cases {
        let (code, body) = get(&app, case, None).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{case}: {body}");
        assert_eq!(
            body, absent,
            "{case}: the same reply as an unknown environment"
        );
        assert!(!body.to_string().contains("secret"), "{case}: {body}");
        assert!(!body.to_string().contains("env-"), "{case}: {body}");
    }
    assert_eq!(project_count().await, projects, "no Project created");
    assert_eq!(operation_count().await, 0, "no Operation started");
}

/// A sleeping Instance answers and stays asleep: no Operation, no Instance write.
#[laravel::test(app = crate::app::testing)]
async fn a_sleeping_instance_resolves_and_stays_asleep(app: Application) {
    fleet().await;
    let id = held("dev", "nap", status::ACTIVE, "env-nap").await;
    idb::set_power(id, power::ASLEEP, Utc::now()).await.unwrap();
    let before = idb::get(id).await.unwrap().unwrap();
    let (code, body) = get(&app, &uri("env-nap", "/srv/workspace/public"), None).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["instance_id"], id);
    assert_eq!(idb::get(id).await.unwrap().unwrap(), before);
    assert_eq!(operation_count().await, 0);
}

/// The Instance's own scope decides, before the path is looked at: a grant to its node, and to its worker node when it
/// has one. An unrelated grant never helps, a denial matches an unknown environment, and a revoked grant ends the
/// answer at the next read.
#[laravel::test(app = crate::app::testing)]
async fn access_follows_the_instances_nodes_now(app: Application) {
    fleet().await;
    let web = held("dev", "web", status::ACTIVE, "env-web").await;
    let split = held("dev", "split", status::ACTIVE, "env-split").await;
    idb::set_worker_node(split, Some("work"), Utc::now())
        .await
        .unwrap();
    peer(&["other", "dev"]).await;

    let (code, body) = get(&app, &uri("env-web", "/srv/workspace"), Some(PEER_IP)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["instance_id"], web);
    let (_, absent) = get(&app, &uri("env-absent", "/srv/workspace"), Some(PEER_IP)).await;
    // No grant to the worker node: denied alike to an unknown environment, for a matching or an unsafe path.
    for path in ["/srv/workspace", "/srv/workspace/../x", "/etc"] {
        let (code, denied) = get(&app, &uri("env-split", path), Some(PEER_IP)).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{path}: {denied}");
        assert_eq!(denied, absent, "{path}");
    }
    db::access::add_grant(PEER, "work", Utc::now())
        .await
        .unwrap();
    let (code, body) = get(&app, &uri("env-split", "/srv/workspace"), Some(PEER_IP)).await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["instance_id"], split);

    assert!(db::access::remove_grant(PEER, "dev").await.unwrap());
    for environment in ["env-web", "env-split"] {
        let (code, body) = get(&app, &uri(environment, "/srv/workspace"), Some(PEER_IP)).await;
        assert_eq!(code, StatusCode::NOT_FOUND, "{environment}: {body}");
        assert_eq!(body, absent, "{environment}");
    }
}

/// Missing, repeated, empty or too long parameters are `422 validation.failed`, and the refusal never repeats them.
#[laravel::test(app = crate::app::testing)]
async fn malformed_input_is_refused_without_echoing_it(app: Application) {
    fleet().await;
    let base = "/api/v1/project-destinations/resolve";
    let long_env = "s".repeat(256);
    let long_path = format!("/srv/workspace/{}", "s".repeat(4096));
    for (bad, field) in [
        (base.to_owned(), "environment_id"),
        (format!("{base}?path=/srv/workspace"), "environment_id"),
        (format!("{base}?environment_id=secret-env"), "path"),
        (
            format!("{base}?environment_id=&path=/srv/workspace"),
            "environment_id",
        ),
        (format!("{base}?environment_id=secret-env&path="), "path"),
        (
            format!(
                "{base}?environment_id=secret-env&environment_id=secret-env&path=/srv/workspace"
            ),
            "environment_id",
        ),
        (
            format!("{base}?environment_id=secret-env&path=/srv/workspace&path=/srv/workspace"),
            "path",
        ),
        (
            format!("{base}?environment_id={long_env}&path=/srv/workspace"),
            "environment_id",
        ),
        (
            format!("{base}?environment_id=secret-env&path={long_path}"),
            "path",
        ),
    ] {
        let (code, body) = get(&app, &bad, None).await;
        assert_eq!(code, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(body["error"]["code"], "validation.failed", "{bad}");
        assert!(body["error"]["details"][field].is_array(), "{bad}: {body}");
        assert!(!body.to_string().contains("secret"), "{bad}: {body}");
        assert!(!body.to_string().contains("sss"), "{bad}: {body}");
    }
}
