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

/// An app-prod node, and the app-dev node the candidates run on.
async fn prod_node() {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::insert_node("prod", "h", &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("prod", "app-prod", "active", Utc::now())
        .await
        .unwrap();
}

fn clone_url(id: i64) -> String {
    format!("/api/v1/instances/{id}/clone")
}

#[laravel::test(app = crate::app::testing)]
async fn a_clone_records_a_production_instance_with_its_route_and_secret_env(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let now = Utc::now();
    let cluster = db::clusters::insert(
        &db::clusters::Fields {
            name: "Production".into(),
            tld: Some("prod".into()),
            old_orbit_upstream: None,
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

/// An active production Instance of Project `shop` serving `2…` with `1…` retained. Answers its id.
async fn serving(s: &crate::api::tests::TestState) -> i64 {
    prod_node().await;
    let dev = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let (_, body) = call(
        s,
        Method::POST,
        &clone_url(dev),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
    )
    .await;
    settle(s, &body["data"]).await;
    let id = body["data"]["input"]["instance_id"].as_i64().unwrap();
    idb::set_status(id, status::ACTIVE, Utc::now())
        .await
        .unwrap();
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
    id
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
async fn a_rollback_is_history_that_pauses_auto_deploy_and_blocks_the_rolled_away_commit(
    app: Application,
) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let (c1, c2) = ("1".repeat(40), "2".repeat(40));
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["auto_deploy"]["enabled"], true);
    assert!(res["data"]["warning"].is_string(), "no merge check warns");
    // Enabled and unpaused, an automatic deploy of a new commit is admitted.
    let c3 = "3".repeat(40);
    let op = crate::operations::auto_deploy::admit(&s, id, &c3)
        .await
        .unwrap();
    assert_eq!(op.input["origin"], "automatic");
    settle(&s, &json!({"id": op.id})).await;
    // The rollback (it fails at the missing node) is a history row all the same.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
    let (_, list) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{id}/deployments"),
        None,
    )
    .await;
    let rows = list["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["kind"], "rollback");
    assert_eq!(rows[0]["commit"], json!(c1));
    assert_eq!(rows[0]["from_commit"], json!(c2));
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[1]["triggered_by"], "automatic");
    assert_eq!(rows[1]["commit"], json!(c3));
    let (st, shown) = call(
        &s,
        Method::GET,
        &format!("/api/v1/deployments/{}", rows[0]["id"]),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(shown["data"]["events"].is_array());
    let (st, _) = call(&s, Method::GET, "/api/v1/deployments/999999", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // An unchanged tick does not repeat Activity or alerts.
    let now = Utc::now();
    for minute in [0, 1] {
        let i = idb::get(id).await.unwrap().unwrap();
        crate::operations::auto_deploy::tick_one_at(
            &s,
            &i,
            now + chrono::Duration::minutes(minute),
        )
        .await
        .unwrap();
    }
    let activities = |command| {
        format!("/api/v1/activities?command={command}&target_type=instance&target_id={id}")
    };
    let (_, logs) = call(&s, Method::GET, &activities("auto_deploy.paused"), None).await;
    assert_eq!(logs["data"].as_array().unwrap().len(), 1);
    let (_, logs) = call(&s, Method::GET, &activities("instance.deploy"), None).await;
    assert_eq!(logs["data"][0]["operation_id"], op.id.to_string());
    let (_, alerts) = call(&s, Method::GET, &activities("release:alert"), None).await;
    let alerts = alerts["data"].as_array().unwrap();
    assert_eq!(alerts.len(), 2);
    let mut kinds = Vec::new();
    for row in alerts {
        let (_, detail) = call(
            &s,
            Method::GET,
            &format!("/api/v1/activities/{}", row["id"]),
            None,
        )
        .await;
        kinds.push(detail["data"]["properties"]["kind"].clone());
    }
    assert!(kinds.contains(&json!("instance_deploy_failed")));
    assert!(kinds.contains(&json!("instance_deploy_paused")));

    // The rollback paused automatic deployment, and blocks c2 even after a resume.
    let err = crate::operations::auto_deploy::admit(&s, id, &c3)
        .await
        .unwrap_err();
    assert_eq!(err.0, "deployment.paused");
    call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    let err = crate::operations::auto_deploy::admit(&s, id, &c2)
        .await
        .unwrap_err();
    assert_eq!(err.0, "deployment.commit_blocked");
    // A manual deploy pauses it too.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": c3})),
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{res}");
    settle(&s, &res["data"]).await;
    let err = crate::operations::auto_deploy::admit(&s, id, &c3)
        .await
        .unwrap_err();
    assert_eq!(err.0, "deployment.paused");
    // Disabled, nothing is admitted.
    let (_, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/disable"),
        None,
    )
    .await;
    assert_eq!(res["data"]["auto_deploy"]["enabled"], false);
    let err = crate::operations::auto_deploy::admit(&s, id, &c3)
        .await
        .unwrap_err();
    assert_eq!(err.0, "deployment.paused");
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
        include_str!("../../../github/test_app_key.pem"),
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
/// the Gateway still records the agent's Process result in one transaction.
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
async fn clone_refuses_reserved_platform_hostnames_and_invalid_domains(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    for reserved in [
        "gateway.orbit",
        "Gateway.Orbit",
        "metrics.orbit",
        "reverb.orbit",
        "analytics.orbit",
    ] {
        let (st, res) = call(
            &s,
            Method::POST,
            &clone_url(candidate),
            Some(json!({"node": "prod", "name": "production", "domain": reserved})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{reserved}: {res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict", "{reserved}");
    }
    for invalid in ["*.orbit", "*.a.orbit", "localhost", "*.com"] {
        let (st, res) = call(
            &s,
            Method::POST,
            &clone_url(candidate),
            Some(json!({"node": "prod", "name": "production", "domain": invalid})),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}: {res}");
        assert_eq!(res["error"]["code"], "validation.failed", "{invalid}");
    }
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

    let (status, spawned) = call(&s, Method::POST, &format!("{base}/rollback"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{spawned}");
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

fn production_source_app() -> Application {
    crate::app::testing_with(|state| {
        state.github_api = "https://api.github.test".into();
        state.release_alert_webhook = Some(crate::release_alerts::WebhookConfig {
            url: "https://hooks.test/deploy".into(),
            secret: "test-secret".into(),
        });
    })
}

#[laravel::test(app = production_source_app)]
async fn a_failed_merge_check_is_rechecked_in_five_minutes_and_pending_checks_can_alert(
    app: Application,
) {
    use crate::operations::auto_deploy::tick_one_at;
    use chrono::Duration;
    use laravel::http::client;

    let s = state(&app).await;
    let id = serving(&s).await;
    crate::github::token::cache_tests::store_app(crate::github::tests::TEST_KEY).await;
    let c2 = "2".repeat(40);
    let c3 = "3".repeat(40);
    let check = |status: &str, conclusion: Option<&str>| {
        json!({"total_count": 1, "check_runs": [{
            "id": 1, "name": "ci", "head_sha": c3, "app": {"slug": "github-actions"},
            "status": status, "conclusion": conclusion,
        }]})
    };
    let token = |name: &str| {
        json!({
            "token": format!("ghs_{name}"),
            "expires_at": (Utc::now() + Duration::minutes(59)).to_rfc3339(),
            "permissions": {name: "read", "metadata": "read"},
        })
    };
    let head_path = "api.github.test/repos/a/shop/git/ref/heads/main";
    let commits_path = "api.github.test/repos/a/shop/commits?*";
    let checks_path = "api.github.test/repos/a/shop/commits/*/check-runs?*";
    let http = client::fake()
        .with(
            "api.github.test/repos/a/shop/installation",
            json!({"id": 8}),
        )
        .with(
            "api.github.test/app/installations/8/access_tokens",
            client::sequence()
                .push(token("contents"))
                .push(token("checks")),
        )
        .with(head_path, json!({"object": {"sha": c3, "type": "commit"}}))
        .with(
            commits_path,
            json!([{"sha": c3, "parents": [{"sha": c2}]}, {"sha": c2, "parents": []}]),
        )
        .with(
            "api.github.test/repos/a/shop/compare/*",
            json!({"status": "ahead"}),
        )
        .with(
            checks_path,
            client::sequence()
                .push(check("completed", Some("failure")))
                .push(check("in_progress", None))
                .push(check("in_progress", None))
                .push(check("in_progress", None))
                .push(check("completed", Some("success"))),
        )
        .with("hooks.test/deploy", client::response().status(204))
        .prevent_stray_requests();

    let base = format!("/api/v1/instances/{id}/auto-deploy");
    let (status, _) = call(
        &s,
        Method::PUT,
        &format!("{base}/policy"),
        Some(json!({"merge_check": "ci"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&s, Method::POST, &format!("{base}/enable"), None).await;
    assert_eq!(status, StatusCode::OK);
    let now = Utc::now();
    for (offset, expected, reads) in [
        (0, "gate_failed", 1),
        (299, "gate_failed", 1),
        (300, "gate_pending", 2),
        (2100, "gate_pending", 3),
        (2160, "gate_pending", 4),
    ] {
        let i = idb::get(id).await.unwrap().unwrap();
        tick_one_at(&s, &i, now + Duration::seconds(offset))
            .await
            .unwrap();
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
        let last = &shown["data"]["auto_deploy"]["last"];
        assert_eq!(last["result"], expected, "{last}");
        assert_eq!(
            last["gate_recheck_at"].as_str().is_some(),
            expected == "gate_failed"
        );
        assert!(last.get("_internal").is_none());
        assert_eq!(
            http.recorded()
                .iter()
                .filter(|(request, _)| request.url().contains("check-runs?"))
                .count(),
            reads
        );
    }
    let (_, rows) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities?command=release:alert&target_type=instance&target_id={id}"),
        None,
    )
    .await;
    assert_eq!(rows["data"].as_array().unwrap().len(), 1);
    let (_, alert) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities/{}", rows["data"][0]["id"]),
        None,
    )
    .await;
    assert_eq!(
        alert["data"]["properties"]["kind"],
        "instance_deploy_stalled"
    );
    assert_eq!(alert["data"]["properties"]["subject"]["sha"], c3);
    assert_eq!(alert["data"]["properties"]["webhook"]["outcome"], "done");
    let requests = http.recorded();
    let mut hooks = requests
        .iter()
        .filter(|(request, _)| request.url().contains("hooks.test"));
    let (hook, _) = hooks.next().expect("signed webhook");
    assert!(hooks.next().is_none());
    let body = std::str::from_utf8(hook.body()).unwrap();
    let timestamp = hook.header("X-Orbit-Timestamp").unwrap().parse().unwrap();
    let expected = crate::release_alerts::sign(timestamp, body, "test-secret");
    assert_eq!(
        hook.header("X-Orbit-Signature").unwrap(),
        format!("sha256={expected}")
    );
    let payload: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(payload["event"], "release.alert");
    assert_eq!(payload["kind"], "instance_deploy_stalled");

    let source = format!("/api/v1/instances/{id}/deployment-source");
    let (status, head) = call(&s, Method::GET, &format!("{source}/head"), None).await;
    assert_eq!(status, StatusCode::OK, "{head}");
    assert_eq!(head["data"], json!({"head": c3, "branch": "main"}));
    let (status, commits) = call(
        &s,
        Method::GET,
        &format!("{source}/commits?base={c2}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{commits}");
    assert_eq!(commits["data"]["head"], c3);
    assert_eq!(commits["data"]["commits"][0]["descends"], true);
    let (status, checks) = call(
        &s,
        Method::GET,
        &format!("{source}/checks?commit={c3}"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{checks}");
    assert_eq!(checks["data"]["gate"], "ci");
    assert_eq!(checks["data"]["state"], "passed");
}
