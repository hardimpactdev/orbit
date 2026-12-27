use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, state};
use crate::db::{self, instances::status as instance_status};
use orbit_hub_test_support::instance_on;

const SECRET: &str = "s3cret-token";

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or_default()
}

async fn instance(slug: &str, status: &str) -> i64 {
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    instance_on("dev", slug, "laravel-app", status).await
}

async fn post(s: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, uri, body).await
}

#[laravel::test(app = crate::app::testing)]
async fn project_schedules_are_named_specs_with_hidden_commands_in_lists(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/schedules";
    let def = json!({"name": "scheduler", "environments": ["development"],
                     "spec": {"command": format!("php artisan schedule:run --token={SECRET}"), "calendar": "minutely", "timeout_seconds": 60}});
    let (status, created) = post(&s, url, Some(def.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["data"]["spec"]["calendar"], "minutely");
    let (status, res) = post(&s, url, Some(def.clone())).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "project_schedule.name_taken");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert!(listed["data"][0]["spec"].get("command").is_none());
    let (_, shown) = call(&s, Method::GET, &format!("{url}/scheduler"), None).await;
    assert!(
        shown["data"]["spec"]["command"]
            .as_str()
            .unwrap()
            .contains(SECRET)
    );

    for (change, field) in [
        (json!({"environments": []}), "environments"),
        (json!({"environments": ["staging"]}), "environments"),
        (
            json!({"environments": ["development", "development"]}),
            "environments",
        ),
        (json!({"name": "Bad"}), "name"),
        (
            json!({"spec": {"command": "x", "calendar": "* * * * *", "timeout_seconds": 1}}),
            "spec",
        ),
        (
            json!({"spec": {"command": "x", "calendar": "daily", "timeout_seconds": 0}}),
            "spec",
        ),
    ] {
        let mut b = def.clone();
        b["name"] = json!("other");
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let (status, res) = post(&s, url, Some(b)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{change}");
        assert_eq!(res["error"]["code"], "validation.failed", "{res}");
        assert!(res["error"]["details"][field].is_array(), "{field}: {res}");
    }
    let (status, res) = post(&s, url, Some(json!({"name": "x"}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");

    let mut changed = def.clone();
    changed["name"] = json!("runner");
    changed["environments"] = json!(["production", "development"]);
    let (status, updated) = call(&s, Method::PUT, &format!("{url}/scheduler"), Some(changed)).await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["name"], "runner");
    assert_eq!(updated["data"]["id"], created["data"]["id"]);
    let (status, _) = call(&s, Method::GET, &format!("{url}/scheduler"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&s, Method::DELETE, &format!("{url}/runner"), None).await;
    assert_eq!(status, StatusCode::OK);
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"], json!([]));
}

#[laravel::test(app = crate::app::testing)]
async fn project_schedules_list_by_name_replace_their_spec_and_refuse_a_taken_name(
    app: Application,
) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/schedules";
    let def = |name: &str, command: &str, calendar: &str| {
        json!({"name": name, "environments": ["development"],
               "spec": {"command": command, "calendar": calendar, "timeout_seconds": 120}})
    };
    for (name, command) in [("nightly-b", "echo two"), ("hourly-a", "echo one")] {
        let (status, res) = post(&s, url, Some(def(name, command, "daily"))).await;
        assert_eq!(status, StatusCode::CREATED, "{res}");
    }
    let (status, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(status, StatusCode::OK);
    for (at, name) in ["hourly-a", "nightly-b"].into_iter().enumerate() {
        assert_eq!(listed["data"][at]["name"], name);
        assert_eq!(
            listed["data"][at]["spec"],
            json!({"calendar": "daily", "timeout_seconds": 120}),
            "a list leaves the command out"
        );
    }

    let (status, res) = call(
        &s,
        Method::PUT,
        &format!("{url}/hourly-a"),
        Some(def("nightly-b", "echo clash", "hourly")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(code(&res), "project_schedule.name_taken");
    let (_, shown) = call(&s, Method::GET, &format!("{url}/hourly-a"), None).await;
    assert_eq!(
        shown["data"]["spec"],
        json!({"command": "echo one", "calendar": "daily", "timeout_seconds": 120}),
        "a refused rename changes nothing"
    );

    let mut replaced = def("hourly-a", "echo updated", "hourly");
    replaced["environments"] = json!(["development", "production"]);
    replaced["spec"]["timeout_seconds"] = json!(600);
    let (status, res) = call(
        &s,
        Method::PUT,
        &format!("{url}/hourly-a"),
        Some(replaced.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, shown) = call(&s, Method::GET, &format!("{url}/hourly-a"), None).await;
    for field in ["name", "environments", "spec"] {
        assert_eq!(shown["data"][field], replaced[field], "{field}");
    }

    let valid = || Some(def("renamed", "true", "daily"));
    let missing = format!("{url}/no-such-schedule");
    let no_project = "/api/v1/projects/no-such-project/schedules";
    for (method, uri, body) in [
        (Method::GET, missing.as_str(), None),
        (Method::PUT, missing.as_str(), valid()),
        (Method::DELETE, missing.as_str(), None),
        (Method::GET, no_project, None),
        (Method::POST, no_project, valid()),
    ] {
        let (status, res) = call(&s, method.clone(), uri, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}: {res}");
        assert_eq!(code(&res), "not_found", "{method} {uri}");
    }
    assert_eq!(crate::api::tests::operation_count().await, 0);
}

#[laravel::test(app = crate::app::testing)]
async fn dev_deploy_steps_follow_orbits_list_rules(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/dev-deploy-steps";
    let (status, created) = post(
        &s,
        url,
        Some(json!({"name": "composer", "command": "composer install",
        "inputs": ["composer.lock", "apps/web/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["data"],
        json!({"name": "composer", "command": "composer install", "timeout_seconds": 300, "required": true,
               "inputs": ["composer.lock", "apps/web"]})
    );
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "warm", "command": "php artisan optimize",
        "required": false, "timeout_seconds": 900, "before": "composer"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    // 300 + 900 + 900 + 900 + 900 > 3600 refuses.
    for name in ["a", "b"] {
        let (status, _) = post(
            &s,
            url,
            Some(json!({"name": name, "command": "x", "timeout_seconds": 900})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "c", "command": "x", "timeout_seconds": 900})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (_, listed) = call(&s, Method::GET, url, None).await;
    let names: Vec<&str> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["warm", "composer", "a", "b"]);
    // `null` clears the inputs; a missing member keeps them.
    let (status, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"required": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(
        updated["data"]["inputs"],
        json!(["composer.lock", "apps/web"])
    );
    let (status, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": ["apps/api/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["data"]["inputs"], json!(["apps/api"]));
    let (status, invalid) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": ["apps/api", "apps/api/"]})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid["error"]["details"]["inputs"].is_array());
    let (_, updated) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({"inputs": null})),
    )
    .await;
    assert_eq!(updated["data"]["inputs"], json!([]));
    let (status, _) = call(
        &s,
        Method::PATCH,
        &format!("{url}/composer"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("{url}/nope"),
        Some(json!({"command": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "development_deploy_step.not_found");
    let (status, removed) = call(&s, Method::DELETE, &format!("{url}/a"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(removed["data"]["name"], "a");
}

#[laravel::test(app = crate::app::testing)]
async fn teardown_steps_follow_the_setup_step_rules(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/teardown-steps";
    let (status, created) = post(
        &s,
        url,
        Some(json!({"name": "drop", "command": "php artisan db:wipe"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(
        created["data"],
        json!({"name": "drop", "command": "php artisan db:wipe", "timeout_seconds": 240})
    );
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "x", "command": "x", "inputs": []})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "teardown steps take no inputs"
    );
    // A teardown step runs up to 900 s; past the old 540 s total is fine, and `rebalance` is no field.
    let (status, _) = post(
        &s,
        url,
        Some(json!({"name": "notify", "command": "x", "timeout_seconds": 901})),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = post(
        &s,
        url,
        Some(
            json!({"name": "notify", "command": "x", "timeout_seconds": 400,
        "before": "drop", "rebalance": [{"name": "drop", "timeout_seconds": 100}]}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = post(
        &s,
        url,
        Some(json!({"name": "notify", "command": "x", "timeout_seconds": 900, "before": "drop"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let (_, listed) = call(&s, Method::GET, url, None).await;
    assert_eq!(listed["data"][0]["name"], "notify");
    assert_eq!(listed["data"][0]["timeout_seconds"], 900);
    assert_eq!(listed["data"][1]["timeout_seconds"], 240);
    let (status, res) = call(&s, Method::PATCH, &format!("{url}/drop"), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(code(&res), "validation.failed");
    assert!(res["error"]["details"]["body"].is_array(), "{res}");
    let (status, res) = call(&s, Method::DELETE, &format!("{url}/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "teardown_step.not_found");
    let (status, _) = call(&s, Method::DELETE, &format!("{url}/drop"), None).await;
    assert_eq!(status, StatusCode::OK);
}

async fn step_names(s: &TestState, url: &str) -> Vec<String> {
    let (status, listed) = call(s, Method::GET, url, None).await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let steps = listed["data"].as_array().unwrap();
    steps
        .iter()
        .map(|step| step["name"].as_str().unwrap().to_owned())
        .collect()
}

/// `after` puts a dev deploy or teardown step behind the named one, on create and on update. An unknown name, or
/// `before` beside it, is refused and changes nothing.
#[laravel::test(app = crate::app::testing)]
async fn steps_go_after_the_named_step(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    for list in ["dev-deploy-steps", "teardown-steps"] {
        let url = format!("/api/v1/projects/shop/{list}");
        for body in [
            json!({"name": "first", "command": "true"}),
            json!({"name": "last", "command": "true"}),
            json!({"name": "middle", "command": "true", "after": "first"}),
        ] {
            let (status, res) = post(&s, &url, Some(body)).await;
            assert_eq!(status, StatusCode::CREATED, "{list}: {res}");
        }
        assert_eq!(
            step_names(&s, &url).await,
            ["first", "middle", "last"],
            "{list}"
        );

        let first = format!("{url}/first");
        let (status, res) = call(&s, Method::PATCH, &first, Some(json!({"after": "last"}))).await;
        assert_eq!(status, StatusCode::OK, "{list}: {res}");
        let moved = ["middle", "last", "first"];
        assert_eq!(step_names(&s, &url).await, moved, "{list}");

        for (placement, field) in [
            (json!({"after": "nope"}), "after"),
            // A step cannot follow itself.
            (json!({"after": "first"}), "after"),
            (json!({"after": "last", "before": "middle"}), "before"),
        ] {
            let (status, res) = call(&s, Method::PATCH, &first, Some(placement.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{list}: {res}");
            assert!(res["error"]["details"][field].is_array(), "{list}: {res}");
            if placement["after"] == "first" {
                continue;
            }
            let mut created = placement;
            created["name"] = json!("extra");
            created["command"] = json!("true");
            let (status, res) = post(&s, &url, Some(created)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{list}: {res}");
            assert!(res["error"]["details"][field].is_array(), "{list}: {res}");
        }
        assert_eq!(step_names(&s, &url).await, moved, "{list}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_teardown_step_update_changes_only_the_given_fields(app: Application) {
    let s = state(&app).await;
    instance("shop", instance_status::ACTIVE).await;
    let url = "/api/v1/projects/shop/teardown-steps";
    for name in ["dump", "drop", "notify"] {
        let body = json!({"name": name, "command": format!("echo {name}"), "timeout_seconds": 100});
        let (status, res) = post(&s, url, Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{res}");
    }
    let update = async |step: &str, body: Value| {
        call(&s, Method::PATCH, &format!("{url}/{step}"), Some(body)).await
    };
    for (body, command, timeout, order) in [
        (
            json!({"command": "echo changed"}),
            "echo changed",
            100,
            ["dump", "drop", "notify"],
        ),
        (
            json!({"timeout_seconds": 900}),
            "echo changed",
            900,
            ["dump", "drop", "notify"],
        ),
        (
            json!({"before": "dump"}),
            "echo changed",
            900,
            ["drop", "dump", "notify"],
        ),
        (
            json!({"after": "notify", "command": "echo moved", "timeout_seconds": 60}),
            "echo moved",
            60,
            ["dump", "notify", "drop"],
        ),
    ] {
        let (status, res) = update("drop", body).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let step = json!({"name": "drop", "command": command, "timeout_seconds": timeout});
        assert_eq!(res["data"], step);
        assert_eq!(step_names(&s, url).await, order);
    }

    let (_, before) = call(&s, Method::GET, url, None).await;
    for (body, field) in [
        (json!({"command": ""}), "command"),
        (json!({"command": "echo \u{0}"}), "command"),
        (json!({"command": "x".repeat(16 * 1024 + 1)}), "command"),
        (json!({"timeout_seconds": 0}), "timeout_seconds"),
        (json!({"timeout_seconds": 901}), "timeout_seconds"),
        (json!({"before": "nope"}), "before"),
        (json!({"after": "nope"}), "after"),
        (json!({"before": "dump", "after": "notify"}), "before"),
    ] {
        // The valid command beside a refused field is not stored either.
        let mut body = body;
        if field != "command" {
            body["command"] = json!("echo refused");
        }
        let (status, res) = update("drop", body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{field}: {res}");
        assert_eq!(code(&res), "validation.failed", "{field}");
        assert!(res["error"]["details"][field].is_array(), "{field}: {res}");
    }
    let (status, res) = update("nope", json!({"command": "true"})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(code(&res), "teardown_step.not_found");
    let (_, after) = call(&s, Method::GET, url, None).await;
    assert_eq!(after, before);
}
