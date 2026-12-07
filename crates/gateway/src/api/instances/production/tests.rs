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
    let candidate = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let (st, body) = call(
        &s,
        Method::POST,
        &clone_url(candidate),
        Some(json!({"node": "prod", "name": "production", "domain": "shop.orbit"})),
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
    assert_eq!(routes[0].domain, "shop.orbit");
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

#[laravel::test(app = crate::app::testing)]
async fn deploy_rollback_and_auto_deploy_record_activity_and_release_alerts(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let c3 = "3".repeat(40);
    // Enable auto-deploy, run an automatic deploy (fails offline) and verify Activity rows.
    let (st, _) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let op = crate::operations::auto_deploy::admit(&s, id, &c3)
        .await
        .unwrap();
    settle(&s, &json!({"id": op.id})).await;

    let (_, acts) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities?target_type=instance&target_id={id}&limit=50"),
        None,
    )
    .await;
    let rows = acts["data"].as_array().unwrap();
    let run_act = rows
        .iter()
        .find(|a| a["command"] == "instance.deploy")
        .expect("deployment run Activity");
    assert_eq!(run_act["status"], "failed");
    assert_eq!(run_act["operation_id"], json!(op.id.to_string()));
    assert_eq!(run_act["target_node"], "prod");
    let (_, full_run) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities/{}", run_act["id"]),
        None,
    )
    .await;
    assert_eq!(full_run["data"]["properties"]["origin"], "automatic");
    assert_eq!(full_run["data"]["properties"]["commit"], json!(c3));
    assert!(full_run["data"]["properties"]["deployment_id"].is_i64());

    // A tick after the failed automatic deploy raises one `instance_deploy_failed` release alert.
    let now = Utc::now();
    let inst = idb::get(id).await.unwrap().unwrap();
    // No git repo configured for local offline test: tick sees failed source read, still raises failed deploy alert once.
    crate::operations::auto_deploy::tick_one_at(&s, &inst, now)
        .await
        .unwrap();
    let inst2 = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&s, &inst2, now + chrono::Duration::minutes(1))
        .await
        .unwrap();

    let (_, alerts) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities?command=release:alert&target_type=instance&target_id={id}"),
        None,
    )
    .await;
    let alert_rows = alerts["data"].as_array().unwrap();
    assert_eq!(alert_rows.len(), 1, "alert fires once per commit: {alerts}");
    let (_, alert_detail) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities/{}", alert_rows[0]["id"]),
        None,
    )
    .await;
    assert_eq!(
        alert_detail["data"]["properties"]["kind"],
        "instance_deploy_failed"
    );
    assert_eq!(
        alert_detail["data"]["properties"]["subject"]["target"],
        format!("instance:{id}")
    );
    assert_eq!(alert_detail["data"]["properties"]["subject"]["sha"], c3);
    assert_eq!(
        alert_detail["data"]["properties"]["webhook"]["outcome"],
        "skipped"
    );

    // Tick wrote `auto_deploy.failed` once, not twice.
    let (_, ad_acts) = call(
        &s,
        Method::GET,
        &format!(
            "/api/v1/activities?command=auto_deploy.failed&target_type=instance&target_id={id}"
        ),
        None,
    )
    .await;
    assert_eq!(ad_acts["data"].as_array().unwrap().len(), 1);

    // A rollback records both `instance:rollback` (API) and `instance.rollback` (run), pauses auto-deploy,
    // and the next tick raises `auto_deploy.paused` + one `instance_deploy_paused` release alert.
    let (st, rb) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED);
    settle(&s, &rb["data"]).await;

    let inst3 = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&s, &inst3, now + chrono::Duration::minutes(2))
        .await
        .unwrap();
    let inst4 = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&s, &inst4, now + chrono::Duration::minutes(3))
        .await
        .unwrap();

    let (_, rb_acts) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities?command=instance.rollback&target_type=instance&target_id={id}"),
        None,
    )
    .await;
    assert_eq!(rb_acts["data"].as_array().unwrap().len(), 1);

    let (_, paused_acts) = call(
        &s,
        Method::GET,
        &format!(
            "/api/v1/activities?command=auto_deploy.paused&target_type=instance&target_id={id}"
        ),
        None,
    )
    .await;
    assert_eq!(paused_acts["data"].as_array().unwrap().len(), 1);

    let (_, all_alerts) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities?command=release:alert&target_type=instance&target_id={id}"),
        None,
    )
    .await;
    assert_eq!(all_alerts["data"].as_array().unwrap().len(), 2);
    let (_, paused_alert) = call(
        &s,
        Method::GET,
        &format!("/api/v1/activities/{}", all_alerts["data"][0]["id"]),
        None,
    )
    .await;
    assert_eq!(
        paused_alert["data"]["properties"]["kind"],
        "instance_deploy_paused"
    );

    // Public instance view strips internal cache/dedup keys.
    let (_, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"]["last"]["result"], "paused");
    assert!(shown["data"]["auto_deploy"]["last"].get("_internal").is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn failed_gate_rechecks_after_five_minutes_and_stalled_commit_alerts_at_thirty(
    app: Application,
) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use axum::{Router, routing::get};

    let c2 = "2".repeat(40);
    let c3 = "3".repeat(40);
    let c4 = "4".repeat(40);
    let commits_calls = Arc::new(AtomicUsize::new(0));
    let checks_calls = Arc::new(AtomicUsize::new(0));
    let mode = Arc::new(std::sync::Mutex::new(("failed".to_owned(), c3.clone())));

    let router = Router::new()
        .route(
            "/repos/a/shop/installation",
            get(|| async { axum::Json(json!({"id": 1, "suspended_at": null})) }),
        )
        .route(
            "/app/installations/1/access_tokens",
            axum::routing::post(|axum::Json(body): axum::Json<serde_json::Value>| async move {
                let mut perms = body["permissions"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                perms.insert("metadata".into(), json!("read"));
                let expires = (Utc::now() + chrono::Duration::minutes(30))
                    .format("%Y-%m-%dT%H:%M:%SZ")
                    .to_string();
                axum::Json(json!({
                    "token": "ghs_test_token_1234567890",
                    "expires_at": expires,
                    "permissions": perms,
                }))
            }),
        )
        .route(
            "/repos/a/shop/git/ref/heads/main",
            get({
                let mode = Arc::clone(&mode);
                move || {
                    let head = mode.lock().unwrap().1.clone();
                    async move { axum::Json(json!({"object": {"sha": head, "type": "commit"}})) }
                }
            }),
        )
        .route(
            "/repos/a/shop/compare/{spec}",
            get(|| async { axum::Json(json!({"status": "ahead"})) }),
        )
        .route(
            "/repos/a/shop/commits",
            get({
                let commits_calls = Arc::clone(&commits_calls);
                let mode = Arc::clone(&mode);
                let c2 = c2.clone();
                move || {
                    commits_calls.fetch_add(1, Ordering::SeqCst);
                    let head = mode.lock().unwrap().1.clone();
                    let c2 = c2.clone();
                    async move {
                        axum::Json(json!([
                            {"sha": head, "parents": [{"sha": c2}]},
                            {"sha": c2, "parents": []}
                        ]))
                    }
                }
            }),
        )
        .route(
            "/repos/a/shop/commits/{sha}/check-runs",
            get({
                let checks_calls = Arc::clone(&checks_calls);
                let mode = Arc::clone(&mode);
                move |axum::extract::Path(sha): axum::extract::Path<String>| {
                    checks_calls.fetch_add(1, Ordering::SeqCst);
                    let conclusion = mode.lock().unwrap().0.clone();
                    async move {
                        let (status, conc) = if conclusion == "pending" {
                            ("in_progress", serde_json::Value::Null)
                        } else {
                            ("completed", json!(conclusion))
                        };
                        axum::Json(json!({
                            "total_count": 1,
                            "check_runs": [{
                                "id": 1,
                                "name": "ci",
                                "status": status,
                                "conclusion": conc,
                                "head_sha": sha,
                                "app": {"slug": "github-actions"},
                            }]
                        }))
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // Also start a webhook receiver to prove signed release alert delivery.
    let webhook_received = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
    let wh_router = Router::new().route(
        "/hook",
        axum::routing::post({
            let webhook_received = Arc::clone(&webhook_received);
            move |headers: axum::http::HeaderMap, body: String| {
                let ts = headers
                    .get("x-orbit-timestamp")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                let sig = headers
                    .get("x-orbit-signature")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                webhook_received.lock().unwrap().push((ts, sig, body));
                async { StatusCode::OK }
            }
        }),
    );
    let wh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let wh_addr = wh_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(wh_listener, wh_router).await;
    });

    let base_state = state(&app).await;
    let id = serving(&base_state).await;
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
    db::sql("UPDATE projects SET source_access = 'github_app', repository_identity = 'github.com/a/shop'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (st, _) = call(
        &base_state,
        Method::PUT,
        &format!("/api/v1/instances/{id}/auto-deploy/policy"),
        Some(json!({"merge_check": "ci"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(
        &base_state,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    // Build an AppState pointed at the mock GitHub API and webhook receiver.
    let mut mock = (*base_state).clone();
    mock.github_api = format!("http://{addr}").into();
    mock.release_alert_webhook = Some(crate::release_alerts::WebhookConfig {
        url: format!("http://{wh_addr}/hook"),
        secret: "wh-secret".into(),
    });
    // Seed a dummy GitHub App + installation token? Wait: source_token returns None if no app is installed,
    // which source.rs accepts when sending unauthenticated requests to mock github_api!
    let t0 = Utc::now();

    // Tick 1 (T=0): gate fails -> calls commits + checks once, caches gate_failed for 5 minutes.
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0)
        .await
        .unwrap();
    assert_eq!(commits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checks_calls.load(Ordering::SeqCst), 1);
    let (_, shown) = call(&base_state, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"]["last"]["result"], "gate_failed");
    assert!(shown["data"]["auto_deploy"]["last"]["gate_recheck_at"].is_string());

    // Tick 2 (T+4m59s): still inside 5-minute window -> ZERO additional commits/checks calls!
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::seconds(299))
        .await
        .unwrap();
    assert_eq!(commits_calls.load(Ordering::SeqCst), 1);
    assert_eq!(checks_calls.load(Ordering::SeqCst), 1);

    // Tick 3 (T+5m00s): 5 minutes elapsed -> rechecks! Switch check to pending to test 30m stall too.
    *mode.lock().unwrap() = ("pending".into(), c3.clone());
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(5))
        .await
        .unwrap();
    assert_eq!(commits_calls.load(Ordering::SeqCst), 2);
    assert_eq!(checks_calls.load(Ordering::SeqCst), 2);
    let (_, shown) = call(&base_state, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"]["last"]["result"], "gate_pending");

    // Pending is NOT cached (rechecked at T+6m) and does not alert before 30 minutes (T+34m).
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(6))
        .await
        .unwrap();
    assert_eq!(commits_calls.load(Ordering::SeqCst), 3);
    assert!(webhook_received.lock().unwrap().is_empty());

    // At T+35m (30m since pending started at T+5m): raises `instance_deploy_stalled` + posts signed webhook!
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(35))
        .await
        .unwrap();
    {
        let hooks = webhook_received.lock().unwrap();
        assert_eq!(hooks.len(), 1, "expected 1 stalled webhook");
        let (ts, sig, body) = &hooks[0];
        let expected = format!(
            "sha256={}",
            crate::release_alerts::sign(ts.parse().unwrap(), body, "wh-secret")
        );
        assert_eq!(sig, &expected);
        let payload: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["event"], "release.alert");
        assert_eq!(payload["kind"], "instance_deploy_stalled");
        assert_eq!(payload["subject"]["sha"], c3);
    }

    // A second tick at T+36m does NOT re-alert for the same stall.
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(36))
        .await
        .unwrap();
    assert_eq!(webhook_received.lock().unwrap().len(), 1);

    // When a new head arrives while gate_failed was cached, cache invalidates immediately and green deploys!
    *mode.lock().unwrap() = ("failed".into(), c3.clone());
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(37))
        .await
        .unwrap();
    let before_new_head = commits_calls.load(Ordering::SeqCst);
    *mode.lock().unwrap() = ("success".into(), c4.clone());
    let inst = idb::get(id).await.unwrap().unwrap();
    crate::operations::auto_deploy::tick_one_at(&mock, &inst, t0 + chrono::Duration::minutes(38))
        .await
        .unwrap();
    assert_eq!(commits_calls.load(Ordering::SeqCst), before_new_head + 1);
    let (_, shown) = call(&base_state, Method::GET, &format!("/api/v1/instances/{id}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"]["last"]["result"], "started");
    assert_eq!(shown["data"]["auto_deploy"]["last"]["commit"], c4);
    let op_id = shown["data"]["auto_deploy"]["last"]["operation"]
        .as_str()
        .unwrap();
    settle(&base_state, &json!({"id": op_id})).await;
}

#[laravel::test(app = crate::app::testing)]
async fn a_rollback_supersedes_a_queued_deploy_and_refuses_a_running_one(app: Application) {
    let s = state(&app).await;
    let id = serving(&s).await;
    let c3 = "3".repeat(40);

    // Record a queued deploy (simulating a deploy admitted before its worker claimed it).
    let queued = crate::operations::record_queued(
        "prod",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": id, "commit": c3, "origin": "automatic"}),
    )
    .await
    .unwrap();
    assert_eq!(queued.status, db::Status::Queued);

    // A second deploy while queued is refused with 409 operation.target_busy.
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/deploy"),
        Some(json!({"commit": c3})),
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("operation.target_busy"))
    );

    // Rollback supersedes the queued deploy in one transaction!
    let (st, rb) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{rb}");
    let rb_id = rb["data"]["id"].as_str().unwrap().to_owned();
    let (_, superseded) = call(
        &s,
        Method::GET,
        &format!("/api/v1/operations/{}", queued.id),
        None,
    )
    .await;
    assert_eq!(superseded["data"]["status"], "cancelled");
    assert!(
        superseded["data"]["error"]
            .as_str()
            .unwrap()
            .starts_with("operation.superseded")
    );
    assert_eq!(superseded["data"]["result"]["superseded_by"], rb_id);
    assert_eq!(superseded["data"]["result"]["cancel_requested"], true);
    assert!(superseded["data"]["poll_after_seconds"].is_null());

    // Even if the superseded deploy job wakes up now, claiming it sees Cancelled and leaves it cancelled
    // without creating a deployment row.
    settle(&s, &rb["data"]).await;
    let deps_before = db::deployments::for_instance(id).await.unwrap().len();
    assert_eq!(
        db::claim_operation(queued.id).await.unwrap(),
        db::Claim::Cancelled
    );
    crate::operations::run(&s, queued.clone(), {
        let c3 = c3.clone();
        move |st| crate::operations::instances::deploy(st, id, Some(c3), "automatic".into())
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let after = db::get_operation(queued.id).await.unwrap().unwrap();
    assert_eq!(after.status, db::Status::Cancelled);
    assert_eq!(
        db::deployments::for_instance(id).await.unwrap().len(),
        deps_before
    );

    // Once a deploy has been claimed (`running`), rollback refuses with 409 operation.target_busy!
    let running = crate::operations::record(
        "prod",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": id, "commit": c3, "origin": "manual"}),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("operation.target_busy"))
    );
    assert_eq!(
        res["error"]["details"]["operation_id"],
        running.id.to_string()
    );
    assert_eq!(
        db::get_operation(running.id).await.unwrap().unwrap().status,
        db::Status::Running
    );

    // A refused rollback (no retained release) never supersedes a queued deploy!
    let mut done_running = running.clone();
    done_running.status = db::Status::Failed;
    done_running.finished_at = Some(Utc::now());
    db::finish_operation(&done_running).await.unwrap();
    idb::set_release(
        id,
        &idb::Release {
            container: Some("instance-2-222222222222"),
            address: Some("10.253.0.30"),
            live: Some(&"2".repeat(40)),
            old: None,
            artifact: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let queued2 = crate::operations::record_queued(
        "prod",
        crate::operations::instances::DEPLOY,
        json!({"instance_id": id, "commit": c3, "origin": "manual"}),
    )
    .await
    .unwrap();
    let (st, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/rollback"),
        None,
    )
    .await;
    assert_eq!(
        (st, res["error"]["code"].as_str()),
        (StatusCode::CONFLICT, Some("rollback.release_not_retained"))
    );
    assert_eq!(
        db::get_operation(queued2.id).await.unwrap().unwrap().status,
        db::Status::Queued
    );
}
