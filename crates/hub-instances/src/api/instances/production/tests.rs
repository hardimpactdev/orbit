//! `instance:clone` and `instance:rollback` admission against an in-memory database. NATS is not running, so the
//! Operations fail at the node; the proof on a real node covers the agent.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::json;

use crate::api::instances::tests::{instance_on, settle};
use crate::api::tests::{call, state};
use crate::db;
use crate::db::instances::{self as idb, status};
use orbit_hub_test_support::instances::{clone_url, prod_node, serving};

#[laravel::test(app = crate::app::testing)]
async fn a_clone_records_a_production_instance_with_its_route_and_secret_env(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let now = Utc::now();
    let cluster = db::clusters::insert(
        &db::clusters::Fields {
            name: "Production".into(),
            tld: Some("prod".into()),
        },
        now,
    )
    .await
    .unwrap();
    db::clusters::add_member(cluster, "prod", now)
        .await
        .unwrap();
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let (st, body) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.prod"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["data"]["kind"], "instance.clone");
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &body["data"]).await;
    let i = idb::get(id).await.unwrap().unwrap();
    assert!(i.is_production() && !i.is_default());
    assert_eq!(i.candidate_instance_id, Some(candidate));
    assert_eq!(i.branch.as_deref(), Some("main"));
    assert_eq!(i.starting_commit.as_deref(), Some("abc1234"));
    assert_eq!(i.environment["APP_ENV"], "production");
    assert_eq!(i.environment["APP_DEBUG"], "false");
    let key = i.environment["APP_KEY"].as_str().unwrap().to_owned();
    assert_ne!(
        Some(&json!(key)),
        idb::get(candidate)
            .await
            .unwrap()
            .unwrap()
            .environment
            .get("APP_KEY")
    );
    crate::api::tests::assert_operations_hold_none_of(&[&key]).await;
    // No node answered: the clone failed, its Route is withdrawn but still reserves the domain.
    assert_eq!(i.status, status::FAILED);
    let routes = db::routes::for_instance(id).await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].domain, "shop.prod");
    assert_eq!(routes[0].publication, "private");
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["kind"], "production");
    assert_eq!(shown["data"]["release"]["live"], json!(null));
    assert!(!shown.to_string().contains(&key));
    // One production Instance per Project and node.
    let (st, body) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "second", "domain": "second.orbit"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "instance.production_exists");
}

#[laravel::test(app = crate::app::testing)]
async fn a_clone_needs_an_active_candidate_an_app_prod_node_and_a_free_name(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let body = |node: &str, name: &str| json!({"node": node, "name": name, "domain": "shop.orbit"});
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(body("dev", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.host_unavailable"))
    );
    let (st, _) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(body("prod", "default")),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "p"})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a production Instance needs its domain"
    );
    let failed = instance_on("dev", "blog", "laravel-app", status::FAILED).await;
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(failed),
        Some(body("prod", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.candidate_unavailable"))
    );
    let package = instance_on("dev", "lib", "laravel-package", status::ACTIVE).await;
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(package),
        Some(body("prod", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.candidate_unavailable"))
    );
    // A monorepo candidate at the checkout root `.` has no web root to release.
    let mono = instance_on("dev", "mono", "monorepo", status::ACTIVE).await;
    db::sql(
        "UPDATE projects SET root = '.' WHERE id = (SELECT project_id FROM instances WHERE id = ?1)",
    )
    .unwrap()
    .bind(mono)
    .update()
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(mono),
        Some(body("prod", "production")),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.candidate_unavailable")),
        "{res}"
    );
    assert!(
        res["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("checkout root")),
        "{res}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn a_rollback_needs_a_production_instance_with_a_retained_release(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let dev = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let url = |id: i64| format!("/api/v1/instances/{id}/rollback");
    let (st, res) = call(&s, Method::POST, &url(dev), None).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("instance.rollback_unsupported"))
    );
    let (_, body) = call(
        &s,
        Method::POST,
        &clone_url(dev),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    settle(&s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (st, res) = call(&s, Method::POST, &url(id), None).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("rollback.release_not_retained"))
    );
    let (c1, c2) = ("1".repeat(40), "2".repeat(40));
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-2-222222222222"),
            address: Some("10.253.0.30"),
            live: Some(&c2),
            old: Some(&c1),
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(&s, Method::POST, &url(id), None).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "instance.rollback");
    settle(&s, &res["data"]).await;
    // A production deploy is admitted too; it names the commit once a release serves.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": c1})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
}

#[laravel::test(app = crate::app::testing)]
async fn deploy_steps_keep_each_phase_in_order_and_reach_the_release_plan(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let url = format!("/api/v1/instances/{id}/deploy-steps");
    for (body, code) in [
        (
            json!({"name": "migrate", "command": "php artisan migrate --force"}),
            StatusCode::CREATED,
        ),
        (
            json!({"name": "warm", "command": "php artisan optimize", "phase": "after_activation", "timeout_seconds": 120}),
            StatusCode::CREATED,
        ),
        (
            json!({"name": "composer", "command": "composer install", "before": "migrate"}),
            StatusCode::CREATED,
        ),
        (
            json!({"name": "x", "command": "true", "before": "warm"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"name": "migrate", "command": "true"}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"name": "y", "command": "   "}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"name": "z", "command": "true", "timeout_seconds": 3400}),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        let (st, res) = call(&s, Method::POST, &url, Some(body.clone())).await;
        assert_eq!(st, code, "{body}: {res}");
    }
    let (_, list) = call(&s, Method::GET, &url, None).await;
    let names: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["composer", "migrate", "warm"]);
    // Moving a step to the other phase puts it at that phase's end.
    let (st, res) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"phase": "after_activation"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    let (_, list) = call(&s, Method::GET, &url, None).await;
    let names: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["migrate", "warm", "composer"]);
    let (st, _) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, res) = call(&s, Method::DELETE, &format!("{url}/nope"), None).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::NOT_FOUND, Some("deploy_step.not_found"))
    );
    let (st, _) = call(&s, Method::DELETE, &format!("{url}/composer"), None).await;
    assert_eq!(st, StatusCode::OK);
    // Commands are secrets: no Operation input holds one.
    crate::api::tests::assert_operations_hold_none_of(&["artisan migrate"]).await;
    // A development Instance has no deploy steps.
    let dev = idb::get(id)
        .await
        .unwrap()
        .unwrap()
        .candidate_instance_id
        .unwrap();
    let (st, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{dev}/deploy-steps"),
        None,
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("deployment_config.unavailable"))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn deploy_step_inputs_are_normalized_kept_cleared_and_checked(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let url = format!("/api/v1/instances/{id}/deploy-steps");
    let step = format!("{url}/composer");
    let create = json!({"name": "composer", "command": "composer install",
        "inputs": ["composer.lock", "apps/web/"]});
    let (st, res) = call(&s, Method::POST, &url, Some(create)).await;
    assert_eq!(st, StatusCode::CREATED, "{res}");
    assert_eq!(res["data"]["inputs"], json!(["composer.lock", "apps/web"]));

    for (body, inputs) in [
        (
            json!({"required": false}),
            json!(["composer.lock", "apps/web"]),
        ),
        (json!({"inputs": ["apps/api/"]}), json!(["apps/api"])),
        (json!({"inputs": null}), json!([])),
        (
            json!({"inputs": ["composer.lock"]}),
            json!(["composer.lock"]),
        ),
    ] {
        let (st, res) = call(&s, Method::PATCH, &step, Some(body.clone())).await;
        assert_eq!(st, StatusCode::OK, "{body}: {res}");
        assert_eq!(res["data"]["inputs"], inputs, "{body}");
    }

    // Paths leave the workspace or repeat, and only a step before activation reads inputs.
    for body in [
        json!({"inputs": ["../secrets"]}),
        json!({"inputs": ["/etc/passwd"]}),
        json!({"inputs": ["apps/web", "apps/web/"]}),
        json!({"phase": "after_activation", "inputs": ["composer.lock"]}),
    ] {
        let mut created = body.clone();
        created["name"] = json!("other");
        created["command"] = json!("true");
        for (method, uri, body) in [(Method::POST, &url, created), (Method::PATCH, &step, body)] {
            let (st, res) = call(&s, method.clone(), uri, Some(body.clone())).await;
            assert_eq!(
                st,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{method} {body}: {res}"
            );
            assert!(
                res["error"]["details"]["inputs"].is_array(),
                "{method} {body}: {res}"
            );
        }
    }
    let (_, listed) = call(&s, Method::GET, &url, None).await;
    assert_eq!(listed["data"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["data"][0]["inputs"], json!(["composer.lock"]));
    assert_eq!(listed["data"][0]["phase"], "before_activation");
}

#[laravel::test(app = crate::app::testing)]
async fn an_update_sets_the_branch_and_shared_paths_for_the_next_deploy(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let url = format!("/api/v1/instances/{id}");
    let (_, shown) = call(&s, Method::GET, &url, None).await;
    assert_eq!(shown["data"]["shared_paths"], json!(["storage"]));
    let (st, res) = call(
        &s,
        Method::PATCH,
        &url,
        Some(json!({"branch": "release", "shared_paths": ["storage", "var/uploads"]})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["deployment_branch"], "release");
    assert_eq!(res["data"]["selected_branch"], "main");
    assert_eq!(
        res["data"]["shared_paths"],
        json!(["storage", "var/uploads"])
    );
    let (_, res) = call(&s, Method::PATCH, &url, Some(json!({"shared_paths": []}))).await;
    assert_eq!(res["data"]["shared_paths"], json!([]));
    assert_eq!(
        res["data"]["deployment_branch"], "release",
        "the branch stays"
    );
    let (_, res) = call(&s, Method::PATCH, &url, Some(json!({"shared_paths": null}))).await;
    assert_eq!(res["data"]["shared_paths"], json!(["storage"]));
    for bad in [
        json!({}),
        json!({"branch": "a..b"}),
        json!({"shared_paths": ["../x"]}),
        json!({"auto_deploy": true}),
    ] {
        let (st, _) = call(&s, Method::PATCH, &url, Some(bad.clone())).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn releases_list_live_first_and_defaults_list_none(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let (st, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{id}/releases"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["selected_release"], "222222222222");
    assert_eq!(res["data"]["releases"][0]["selected"], true);
    assert_eq!(res["data"]["releases"][1]["release"], "111111111111");
    let dev = idb::get(id)
        .await
        .unwrap()
        .unwrap()
        .candidate_instance_id
        .unwrap();
    let (st, res) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{dev}/releases"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(res["data"]["releases"], json!([]));
}

#[laravel::test(app = crate::app::testing)]
async fn the_policy_sets_a_readable_merge_check(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let url = format!("/api/v1/instances/{id}/auto-deploy/policy");
    let (st, res) = call(&s, Method::PUT, &url, Some(json!({"merge_check": "ci"}))).await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["auto_deploy"]["merge_check"], "ci");
    let (_, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    assert!(res["data"]["warning"].is_null());
    for bad in [
        json!({}),
        json!({"merge_check": ""}),
        json!({"merge_check": 3}),
        json!({"gate": "ci"}),
    ] {
        let (st, _) = call(&s, Method::PUT, &url, Some(bad.clone())).await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
    }
    // `null` clears the gate; it is not read as the member being absent.
    let (st, res) = call(&s, Method::PUT, &url, Some(json!({"merge_check": null}))).await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["auto_deploy"]["merge_check"], json!(null));
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"]["merge_check"], json!(null));
    // A gate on a Project read through the GitHub CLI cannot be read.
    db::sql("UPDATE projects SET source_access = 'gh_cli'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (st, res) = call(&s, Method::PUT, &url, Some(json!({"merge_check": "ci"}))).await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (
            StatusCode::CONFLICT,
            Some("instance.auto_deploy_gate_unreadable")
        )
    );
}

#[laravel::test(app = crate::app::testing)]
async fn env_sync_of_a_production_instance_writes_live_and_keeps_its_values_secret(
    app: Application,
) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let key = idb::get(id).await.unwrap().unwrap().environment["APP_KEY"]
        .as_str()
        .unwrap()
        .to_owned();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/environment/sync"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "env.sync");
    settle(&s, &res["data"]).await;
    crate::api::tests::assert_operations_hold_none_of(&[&key]).await;
    let dev = idb::get(id)
        .await
        .unwrap()
        .unwrap()
        .candidate_instance_id
        .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{dev}/environment/sync"),
        None,
    )
    .await;
    // A development Instance takes the in-place sync, never the release's.
    if st == StatusCode::ACCEPTED {
        assert_eq!(res["data"]["kind"], "instance.sync_environment", "{res}");
        settle(&s, &res["data"]).await;
    } else {
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "env.owner_unavailable", "{res}");
    }
}

/// The kinds and params of every order the fake agent took, in this test process.
static ORDERS: std::sync::Mutex<Vec<(String, serde_json::Value)>> =
    std::sync::Mutex::new(Vec::new());

/// An agent that records every order and answers it.
fn recording_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            ORDERS
                .lock()
                .unwrap()
                .push((kind.to_owned(), params.clone()));
            Ok(json!({}))
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A rollback never fetches, so it never asks GitHub for a token: it works while GitHub is down.
#[laravel::test(app = recording_agent)]
async fn a_rollback_asks_github_for_no_token(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let agent = s.bus.agent().unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", Utc::now())
        .await
        .unwrap();
    for r in db::routes::for_instance(id).await.unwrap() {
        db::routes::set_status(r.id, "active", Utc::now())
            .await
            .unwrap();
    }
    let identity = db::github::Identity {
        app_id: 77,
        slug: "orbit-acme".into(),
        name: "Orbit Acme".into(),
        owner: "acme".into(),
        owner_type: db::github::OwnerType::Organization,
        url: "https://github.com/apps/orbit-acme".into(),
    };
    db::github::insert_app(
        &identity,
        orbit_hub_test_support::github::TEST_KEY,
        None,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    let http = laravel::http::client::fake().prevent_stray_requests();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
    let rollback = ORDERS
        .lock()
        .unwrap()
        .iter()
        .find(|(kind, _)| kind == orbit_proto::action::INSTANCE_ROLLBACK)
        .map(|(_, params)| params.clone())
        .expect("the rollback order went out");
    assert!(rollback.get("source_token").is_none(), "{rollback}");
    http.assert_nothing_sent();
}

/// Whether the fake node's last release switched over before failing: its readback then names `4…` live.
static SWITCHED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A prod node whose releases fail (at readiness before switching, or after switching when [`SWITCHED`] is set)
/// and whose Caddy converges succeed.
fn failing_releases() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| {
            use orbit_proto::action;
            let gib = 1u64 << 30;
            match kind {
                action::INSTANCE_CAPACITY_READ => Ok(json!({
                    "mem_available": 64 * gib, "pool": {"total": 100 * gib, "used": 0},
                    "preparation": null, "live": null, "live_build_bytes": 0,
                })),
                action::INSTANCE_RELEASE_READ => {
                    let live = if SWITCHED.load(std::sync::atomic::Ordering::SeqCst) {
                        "4".repeat(40)
                    } else {
                        "2".repeat(40)
                    };
                    Ok(
                        json!({"live": live, "old": "1".repeat(40), "address": "10.253.0.30",
                        "artifact": null}),
                    )
                }
                action::INSTANCE_DEPLOY | action::INSTANCE_ROLLBACK => {
                    if SWITCHED.load(std::sync::atomic::Ordering::SeqCst) {
                        Err(orbit_proto::ActionError::coded(
                            "deployment.step_failed",
                            "after-activation step 1 failed; the new release serves",
                        ))
                    } else {
                        Err(orbit_proto::ActionError::coded(
                            "deployment.not_ready",
                            "shop.orbit answered 502 through Caddy",
                        ))
                    }
                }
                action::ROUTE_CADDY_CONVERGE => Ok(json!({"sites": 1, "skipped": []})),
                _ => Err("unexpected action".into()),
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// A failed deploy or rollback keeps the Process records of the release that still serves (and applies the plan
/// when the failure happened after switching), and releases and Caddy converges consider only active Routes.
#[laravel::test(app = failing_releases)]
async fn a_failed_release_follows_what_serves_and_uses_only_active_routes(app: Application) {
    use crate::db::{processes as pdb, routes as rdb};
    SWITCHED.store(false, std::sync::atomic::Ordering::SeqCst);
    let s = state(&app).await;
    let id = serving(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", Utc::now())
        .await
        .unwrap();
    // `shop.orbit` serves; `www`, `pending`, and `gone` are not active and must never be probed or published.
    for r in rdb::for_instance(id).await.unwrap() {
        rdb::set_status(r.id, "active", Utc::now()).await.unwrap();
    }
    for (domain, st) in [
        ("www.shop.orbit", "failed"),
        ("pending.shop.orbit", "pending"),
        ("gone.shop.orbit", "removing"),
    ] {
        let rid = rdb::insert(
            &rdb::NewRoute {
                domain: domain.into(),
                publication: "public".into(),
                node: "prod".into(),
                instance_id: Some(id),
                web_root: None,
                upstream: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(rid, st, Utc::now()).await.unwrap();
    }
    // Caddy converge on `prod` publishes only the active Route `shop.orbit`, never the failed/pending/removing ones.
    let (st, res) = call(
        &s,
        Method::POST,
        "/api/v1/routes/converge",
        Some(json!({"node": "prod"})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
    let published_domains: Vec<String> = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == orbit_proto::action::ROUTE_CADDY_CONVERGE)
        .expect("converge ran")
        .params["sites"]
        .as_array()
        .unwrap()
        .iter()
        .map(|site| site["domain"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(published_domains, ["shop.orbit"]);

    // Processes: an Instance-owned `worker`, a `queue` whose Project process left production, a `web` whose
    // Project process command changed, and a brand-new `ssr` Project process in production.
    let i = idb::get(id).await.unwrap().unwrap();
    let save_def = |pid: &str, name: &str, envs: Vec<&str>, cmd: &str| {
        let project_id = i.project_id;
        let pid = pid.to_owned();
        let name = name.to_owned();
        let envs: Vec<String> = envs.into_iter().map(str::to_owned).collect();
        let cmd = cmd.to_owned();
        async move {
            db::projects::save_project_process(
                &db::projects::ProjectProcess {
                    id: pid,
                    project_id,
                    name,
                    environments: envs,
                    spec: json!({"runtime": "systemd", "command": [cmd]})
                        .as_object()
                        .unwrap()
                        .clone(),
                },
                Utc::now(),
            )
            .await
            .unwrap();
        }
    };
    save_def("id-queue", "queue", vec!["development"], "/bin/queue").await;
    save_def("id-web", "web", vec!["production"], "/bin/new").await;
    save_def("id-ssr", "ssr", vec!["production"], "/bin/ssr").await;

    let mut existing = Vec::new();
    for (name, from, cmd) in [
        ("worker", None, "/bin/worker"),
        ("queue", Some("id-queue".to_owned()), "/bin/queue"),
        ("web", Some("id-web".to_owned()), "/bin/old"),
    ] {
        let p = pdb::insert_process(
            &pdb::NewProcess {
                node: "prod".into(),
                instance_id: Some(id),
                project_process_id: from,
                name: name.into(),
                runtime: "systemd".into(),
                spec: json!({"command": [cmd]}).as_object().unwrap().clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        pdb::set_state(p.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();
        existing.push(p.id);
    }
    let (worker_id, queue_id, web_id) = (existing[0], existing[1], existing[2]);
    let owner = pdb::Owner::Instance(id);
    let release = async |path: &str, body: Option<serde_json::Value>, code: &str| {
        let (st, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/{path}"),
            body,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        settle(&s, &res["data"]).await;
        let op = res["data"]["id"].as_str().unwrap().to_owned();
        let (_, done) = call(&s, Method::GET, &format!("/api/v1/operations/{op}"), None).await;
        assert_eq!(done["data"]["status"], "failed", "{done}");
        assert_eq!(done["data"]["error_code"], code, "{done}");
        done["data"]["error"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };
    let sent_routes = |kind: &str| {
        agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == kind)
            .map(|r| r.params["routes"].clone())
            .collect::<Vec<_>>()
    };

    // Failing before the switch: deploy and rollback leave existing records untouched and remove the new `creating` row.
    let err = release(
        "deploy",
        Some(json!({"commit": "3".repeat(40)})),
        "deployment.not_ready",
    )
    .await;
    assert!(err.starts_with("deployment.not_ready"), "{err}");
    for pid in [worker_id, queue_id, web_id] {
        let p = pdb::get_process(pid).await.unwrap().unwrap();
        assert_eq!(
            (p.status.as_str(), p.runtime_status.as_deref()),
            ("active", Some("active")),
            "process {} changed on pre-switch failure",
            p.name
        );
    }
    assert_eq!(
        pdb::get_process(web_id).await.unwrap().unwrap().spec["command"],
        json!(["/bin/old"])
    );
    assert!(pdb::find_by_name(&owner, "ssr").await.unwrap().is_none());

    let err = release("rollback", None, "deployment.not_ready").await;
    assert!(err.starts_with("deployment.not_ready"), "{err}");
    assert!(pdb::find_by_name(&owner, "ssr").await.unwrap().is_none());
    assert_eq!(
        pdb::get_process(queue_id).await.unwrap().unwrap().status,
        "active"
    );

    let only_active = json!([{"domain": "shop.orbit", "publication": "private"}]);
    assert_eq!(
        sent_routes(orbit_proto::action::INSTANCE_DEPLOY),
        std::slice::from_ref(&only_active)
    );
    assert_eq!(
        sent_routes(orbit_proto::action::INSTANCE_ROLLBACK),
        std::slice::from_ref(&only_active)
    );

    // Failing after the switch (e.g. required after_activation step): readback confirms `4…` serves, so the
    // records follow the new release atomically (`web` takes its new command, `ssr` becomes active, `queue` goes).
    SWITCHED.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = release(
        "deploy",
        Some(json!({"commit": "4".repeat(40)})),
        "deployment.step_failed",
    )
    .await;
    assert!(err.starts_with("deployment.step_failed"), "{err}");
    let inst = idb::get(id).await.unwrap().unwrap();
    assert_eq!(inst.release_live.as_deref(), Some("4".repeat(40).as_str()));
    let worker = pdb::get_process(worker_id).await.unwrap().unwrap();
    assert_eq!(
        (worker.status.as_str(), worker.runtime_status.as_deref()),
        ("active", Some("unknown"))
    );
    let web = pdb::get_process(web_id).await.unwrap().unwrap();
    assert_eq!(
        (web.status.as_str(), web.runtime_status.as_deref()),
        ("active", Some("unknown"))
    );
    assert_eq!(web.spec["command"], json!(["/bin/new"]));
    let ssr = pdb::find_by_name(&owner, "ssr").await.unwrap().unwrap();
    assert_eq!(
        (ssr.status.as_str(), ssr.runtime_status.as_deref()),
        ("active", Some("unknown"))
    );
    assert!(pdb::get_process(queue_id).await.unwrap().is_none());

    // With no active Route, deploy and rollback fail with `deployment.route_unavailable` before contacting the node.
    for r in rdb::for_instance(id).await.unwrap() {
        rdb::set_status(r.id, "failed", Utc::now()).await.unwrap();
    }
    let runs_before = agent.runs().len();
    let err = release(
        "deploy",
        Some(json!({"commit": "5".repeat(40)})),
        "deployment.route_unavailable",
    )
    .await;
    assert!(err.starts_with("deployment.route_unavailable"), "{err}");
    let err = release("rollback", None, "deployment.route_unavailable").await;
    assert!(err.starts_with("deployment.route_unavailable"), "{err}");
    assert_eq!(agent.runs().len(), runs_before);
}

/// A prod node whose deploy succeeds (reporting started Processes) while its follow-up readback fails.
fn readback_fails_agent() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, params| {
            use orbit_proto::action;
            let gib = 1u64 << 30;
            match kind {
                action::INSTANCE_CAPACITY_READ => Ok(json!({
                    "mem_available": 64 * gib, "pool": {"total": 100 * gib, "used": 0},
                    "preparation": null, "live": null, "live_build_bytes": 0,
                })),
                action::INSTANCE_DEPLOY => {
                    let started: Vec<_> = params["processes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|p| json!({"process_id": p["process_id"], "state": "active"}))
                        .collect();
                    Ok(json!({
                        "action": "deploy", "commit": params["commit"], "phases": {},
                        "started": started,
                    }))
                }
                action::INSTANCE_RELEASE_READ => Err("node unreachable".into()),
                _ => Err("unexpected action".into()),
            }
        });
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
        );
    })
}

/// When a production deploy succeeds on the node and only readback fails (`deployment.selection_unconfirmed`),
/// the Hub still records the agent's Process result in one transaction.
#[laravel::test(app = readback_fails_agent)]
async fn a_succeeded_release_whose_readback_fails_still_records_processes(app: Application) {
    use crate::db::{processes as pdb, routes as rdb};
    let s = state(&app).await;
    let id = serving(&s).await;
    let agent = s.bus.agent().unwrap().clone();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", Utc::now())
        .await
        .unwrap();
    for r in rdb::for_instance(id).await.unwrap() {
        rdb::set_status(r.id, "active", Utc::now()).await.unwrap();
    }
    let i = idb::get(id).await.unwrap().unwrap();
    db::projects::save_project_process(
        &db::projects::ProjectProcess {
            id: "id-ssr".into(),
            project_id: i.project_id,
            name: "ssr".into(),
            environments: vec!["production".into()],
            spec: json!({"runtime": "systemd", "command": ["/bin/ssr"]})
                .as_object()
                .unwrap()
                .clone(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": "3".repeat(40)})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
    let op = res["data"]["id"].as_str().unwrap().to_owned();
    let (_, done) = call(&s, Method::GET, &format!("/api/v1/operations/{op}"), None).await;
    assert_eq!(done["data"]["status"], "failed", "{done}");
    assert!(
        done["data"]["error"]
            .as_str()
            .unwrap_or_default()
            .starts_with("deployment.selection_unconfirmed"),
        "{done}"
    );
    let ssr = pdb::find_by_name(&pdb::Owner::Instance(id), "ssr")
        .await
        .unwrap()
        .expect("new Process from succeeded release was recorded");
    assert_eq!(
        (ssr.status.as_str(), ssr.runtime_status.as_deref()),
        ("active", Some("active"))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn rollback_cancels_only_a_queued_deploy_and_preserves_its_block(app: Application) {
    use crate::operations::{self, auto_deploy, instances::DEPLOY};

    let s = state(&app).await;
    let id = serving(&s).await;
    let base = format!("/api/v1/instances/{id}");
    let c3 = "3".repeat(40);
    let queued = operations::record_queued_deploy(
        "prod",
        json!({"instance_id": id, "commit": c3, "origin": "automatic"}),
    )
    .await
    .unwrap();
    let (status, shown) = call(
        &s,
        Method::GET,
        &format!("/api/v1/operations/{}", queued.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(shown["data"]["status"], "queued");
    assert_eq!(shown["data"]["poll_after_seconds"], 2);

    // The cancellation counts last: SQLite refuses it before the rollback's row and its block are there. The other trigger
    // fails the transaction in its very last write, after both counts.
    let node = db::node_ids::require("prod").await.unwrap().to_string();
    let counted = async || orbit_hub_core::testing::counted_operations(DEPLOY, &node).await;
    let run = async |statement: &'static str| {
        db::sql(statement).unwrap().statement().await.unwrap();
    };
    run("CREATE TRIGGER counted_too_early BEFORE INSERT ON counters
         WHEN NEW.series = 'operations' AND NEW.label_3 = 'cancelled' AND NEW.value > 0
              AND NOT (EXISTS (SELECT 1 FROM deployments WHERE kind = 'rollback')
                       AND EXISTS (SELECT 1 FROM deployment_rollback_blocks))
         BEGIN SELECT RAISE(ABORT, 'counted before the rollback was recorded'); END")
    .await;
    run("CREATE TRIGGER roll_back BEFORE INSERT ON counters
         WHEN NEW.series = 'operation_ms' AND NEW.label_2 = 'sum' AND NEW.from_zero = 0
         BEGIN SELECT RAISE(ABORT, 'roll back'); END")
    .await;
    let (status, refused) = call(&s, Method::POST, &format!("{base}/rollback"), None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    let kept = db::get_operation(queued.id).await.unwrap().unwrap();
    assert_eq!(kept.status, db::Status::Queued);
    assert_eq!(counted().await, ([0, 0, 0], 0));
    assert!(db::deployments::for_instance(id).await.unwrap().is_empty());
    assert!(
        db::deployments::rollback_blocks(id)
            .await
            .unwrap()
            .is_empty()
    );
    run("DROP TRIGGER roll_back").await;

    let (status, spawned) = call(&s, Method::POST, &format!("{base}/rollback"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{spawned}");
    assert_eq!(counted().await, ([0, 0, 1], 1));
    let (_, shown) = call(
        &s,
        Method::GET,
        &format!("/api/v1/operations/{}", queued.id),
        None,
    )
    .await;
    assert_eq!(shown["data"]["status"], "cancelled");
    assert_eq!(shown["data"]["error_code"], "operation.superseded");
    assert_eq!(
        shown["data"]["result"]["superseded_by"],
        spawned["data"]["id"]
    );
    assert!(shown["data"]["poll_after_seconds"].is_null());
    let (ran, observed) = tokio::sync::oneshot::channel();
    operations::run(&s, queued, |_| async move {
        let _ = ran.send(());
        Ok(json!(null))
    });
    assert!(observed.await.is_err(), "a superseded deploy ran");
    settle(&s, &spawned["data"]).await;

    // The block survives the same history retention that keeps the API list bounded.
    for index in 0..db::deployments::KEEP {
        let operation = format!("later-{index}");
        db::deployments::open(
            &db::deployments::Start {
                instance_id: id,
                operation: &operation,
                kind: db::deployments::kind::DEPLOY,
                origin: db::deployments::origin::MANUAL,
                branch: Some("main"),
                commit: None,
                from_commit: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::deployments::finish(&operation, &Default::default(), Utc::now())
            .await
            .unwrap();
    }
    assert!(
        db::deployments::for_instance(id)
            .await
            .unwrap()
            .iter()
            .all(|d| d.kind != "rollback")
    );
    let (status, _) = call(
        &s,
        Method::POST,
        &format!("{base}/auto-deploy/enable"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let blocked = auto_deploy::admit(&s, id, &"2".repeat(40))
        .await
        .unwrap_err();
    assert_eq!(blocked.0, "deployment.commit_blocked");

    let claimed =
        operations::record_queued_deploy("prod", json!({"instance_id": id, "commit": c3}))
            .await
            .unwrap();
    assert_eq!(claimed.kind, DEPLOY);
    assert!(db::claim_operation(claimed.id).await.unwrap());
    let (status, refused) = call(&s, Method::POST, &format!("{base}/rollback"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"]["code"], "operation.target_busy");
}

/// A deploy that a restart runs again before its Operation settled, after it ended without a commit, finds one now and
/// succeeds. Its row keeps the first outcome whole.
#[laravel::test(app = crate::app::testing)]
async fn a_replayed_deploy_leaves_its_ended_row_as_it_was(app: Application) {
    use crate::operations::{
        self, JobError,
        deployments::{Run, resolved, tracked},
        instances::DEPLOY,
    };

    let s = state(&app).await;
    let id = serving(&s).await;
    let project = idb::get(id).await.unwrap().unwrap().project_id.to_string();
    let op = operations::record("prod", DEPLOY, json!({"instance_id": id}))
        .await
        .unwrap();
    let (send, rows) = tokio::sync::oneshot::channel();
    operations::run(&s, op, move |_| async move {
        let run = || Run {
            instance_id: id,
            node: "prod",
            kind: db::deployments::kind::DEPLOY,
            origin: db::deployments::origin::MANUAL,
            branch: Some("main"),
            commit: None,
            from_commit: None,
        };
        let row = async || db::deployments::for_instance(id).await.unwrap().remove(0);
        let failed = async { Err(JobError::coded("deployment_config.unavailable", "no head")) };
        tracked(run(), failed).await.unwrap_err();
        let first = row().await;
        let commit = "4".repeat(40);
        let replay = async {
            resolved(&commit).await?;
            Ok(json!({"commit": commit, "live": commit}))
        };
        let done = tracked(run(), replay).await;
        let _ = send.send((first, row().await));
        done
    });
    let (first, replayed) = rows.await.unwrap();
    assert_eq!(first.status, db::deployments::status::FAILED);
    assert_eq!(first.commit, None);
    assert_eq!(replayed, first);
    let all = db::counters::read().await.unwrap();
    let deploys = all.deploys.iter().filter(|one| one.labels[0] == project);
    let deploys: Vec<_> = deploys
        .map(|one| (one.labels[1].as_str(), one.value))
        .collect();
    assert_eq!(deploys, [("failed", 1), ("succeeded", 0)]);
}

#[laravel::test(app = crate::app::testing)]
async fn clone_and_update_validate_normalize_and_lock_worker_node(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    prod_node().await;
    for (name, ip) in [
        ("worker", "10.0.0.12"),
        ("worker-2", "10.0.0.13"),
        ("removing-worker", "10.0.0.14"),
    ] {
        db::insert_node(name, ip, &["app-prod".into()], now)
            .await
            .unwrap();
        db::set_role(name, "app-prod", "active", now).await.unwrap();
    }
    db::node_removal::claim("removing-worker", false, now)
        .await
        .unwrap();

    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;

    // Invalid worker_node inputs on clone: bad name -> 422, unknown -> 422, non-prod -> 409, removing -> 409.
    for (worker, expected_status, expected_code) in [
        (json!("bad node!"), StatusCode::UNPROCESSABLE_ENTITY, None),
        (json!("missing"), StatusCode::UNPROCESSABLE_ENTITY, None),
        (
            json!("dev"),
            StatusCode::CONFLICT,
            Some("instance.host_unavailable"),
        ),
        (
            json!("removing-worker"),
            StatusCode::CONFLICT,
            Some("node.removing"),
        ),
    ] {
        let (st, res) = call(
            &s,
            Method::POST,
            &clone_url(candidate),
            Some(json!({
                "node": "prod",
                "worker_node": worker,
                "name": "production",
                "domain": "shop.orbit"
            })),
        )
        .await;
        assert_eq!(st, expected_status, "{res}");
        if let Some(code) = expected_code {
            assert_eq!(res["error"]["code"], code, "{res}");
        }
    }

    // Clone with worker_node == node normalizes to null.
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({
            "node": "prod",
            "worker_node": "prod",
            "name": "production",
            "domain": "shop.orbit"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let id = res["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &res["data"]).await;
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert!(shown["data"]["worker_node"].is_null(), "{shown}");

    // Clone with a distinct app-prod worker_node persists it.
    let cand2 = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
    let (st, res) = call(
        &s,
        Method::POST,
        &clone_url(cand2),
        Some(json!({
            "node": "prod",
            "worker_node": "worker",
            "name": "production",
            "domain": "blog.orbit"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    let split_id = res["data"]["input"]["instance_id"].as_i64().unwrap();
    settle(&s, &res["data"]).await;
    idb::set_status(split_id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (_, shown) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{split_id}"),
        None,
    )
    .await;
    assert_eq!(shown["data"]["worker_node"], "worker", "{shown}");

    // PATCH worker_node before first release updates it, normalizes same-as-node to null, and rejects bad nodes.
    let patch_url = format!("/api/v1/instances/{id}");
    let (st, res) = call(
        &s,
        Method::PATCH,
        &patch_url,
        Some(json!({"worker_node": "worker-2"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["worker_node"], "worker-2");

    let (st, res) = call(
        &s,
        Method::PATCH,
        &patch_url,
        Some(json!({"worker_node": "prod"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert!(res["data"]["worker_node"].is_null());

    let (st, res) = call(
        &s,
        Method::PATCH,
        &patch_url,
        Some(json!({"worker_node": "worker"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["worker_node"], "worker");

    let (st, res) = call(
        &s,
        Method::PATCH,
        &patch_url,
        Some(json!({"worker_node": null})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert!(res["data"]["worker_node"].is_null());

    // Dev Instance cannot set worker_node.
    let (st, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/instances/{candidate}"),
        Some(json!({"worker_node": "worker"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "deployment_config.unavailable");

    // Once release_live is set, PATCH worker_node is locked with 409 instance.worker_node_locked.
    let commit = "a".repeat(40);
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-2-aaaaaaaaaaaa"),
            address: Some("10.253.0.30"),
            live: Some(&commit),
            old: None,
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::PATCH,
        &patch_url,
        Some(json!({"worker_node": "worker"})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "instance.worker_node_locked");
}
