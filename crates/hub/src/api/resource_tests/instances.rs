//! Instance contracts that exercise the full Gateway router or extension registry.
use crate::api::tests::{GatewayRequests, TestState, call, instance_on, settle, state};
use crate::db::{
    self,
    instances::{self as idb, status},
};
use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_hub_test_support::instances::{clone_url, prod_node, serving};
use serde_json::{Value, json};

const I: &str = "/api/v1/instances";

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, I, Some(body)).await
}

fn code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap()
}

#[laravel::test(app = crate::app::testing)]
async fn dev_default_auto_deploy_policy_is_available_only_on_the_default(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "h", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    let default = instance_on("dev", "shop", "laravel-app", status::ACTIVE).await;
    let project_id = idb::get(default).await.unwrap().unwrap().project_id;
    let feature = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "dev".into(),
            worker_node: None,
            name: "feat-shop".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: Some(default),
            environment: Default::default(),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .id;
    idb::set_status(feature, status::ACTIVE, Utc::now())
        .await
        .unwrap();

    let mut policy = Value::Null;
    for (method, action, body, enabled) in [
        (
            Method::PUT,
            "policy",
            Some(json!({"merge_check": "Required checks"})),
            false,
        ),
        (Method::POST, "enable", None, true),
        (Method::POST, "disable", None, false),
    ] {
        let path = |id| format!("{I}/{id}/auto-deploy/{action}");
        let (st, rejected) = call(&s, method.clone(), &path(feature), body.clone()).await;
        assert_eq!(st, StatusCode::CONFLICT, "{rejected}");
        assert_eq!(code(&rejected), "deployment_config.unavailable");
        let (st, response) = call(&s, method, &path(default), body).await;
        assert_eq!(st, StatusCode::OK, "{response}");
        policy = response["data"]["auto_deploy"].clone();
        assert_eq!(policy["enabled"], enabled);
        assert_eq!(policy["merge_check"], "Required checks");
    }
    let (_, shown) = call(&s, Method::GET, &format!("{I}/{default}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"], policy);
    let (_, shown) = call(&s, Method::GET, &format!("{I}/{feature}"), None).await;
    assert_eq!(shown["data"]["auto_deploy"], Value::Null);
    let (st, response) = call(
        &s,
        Method::GET,
        &format!("{I}/{default}/deploy-steps"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{response}");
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
    let (st, resumed) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{id}/auto-deploy/enable"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{resumed}");
    assert_eq!(
        resumed["data"]["auto_deploy"]["resumed_after"], rows[0]["id"],
        "the resume starts after the rollback"
    );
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
    orbit_hub_test_support::github::store_app(orbit_hub_test_support::github::TEST_KEY).await;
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

#[laravel::test(app = crate::app::testing)]
async fn create_refuses_reserved_platform_hostnames_and_invalid_domains(app: Application) {
    let s = state(&app).await;
    prod_node().await;
    project(&s, "shop", "laravel-app").await;
    for reserved in [
        "gateway.orbit",
        "Gateway.Orbit",
        "metrics.orbit",
        "reverb.orbit",
        "analytics.orbit",
    ] {
        let (status, body) = create(
            &s,
            json!({"project": "shop", "node": "dev", "name": "default", "domain": reserved}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{reserved}: {body}");
        assert_eq!(code(&body), "route.domain_conflict", "{reserved}");
    }
    for invalid in ["*.orbit", "*.a.orbit", "localhost", "*.com"] {
        let (status, body) = create(
            &s,
            json!({"project": "shop", "node": "dev", "name": "default", "domain": invalid}),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{invalid}: {body}"
        );
        assert_eq!(code(&body), "validation.failed", "{invalid}");
    }
}

/// No Gateway endpoint takes a visit to a sleeping Instance: its node wakes it.
#[laravel::test(app = crate::app::testing)]
async fn no_runtime_activation_endpoint_is_left(app: Application) {
    let s = state(&app).await;
    db::insert_node("dev", "10.9.0.5", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    let res = s
        .app
        .request(
            Method::GET,
            format!("/api/v1/runtime-activations/app-instance/{id}"),
        )
        .with_ip([10, 9, 0, 5])
        .await;
    assert_eq!(res.status(), StatusCode::NOT_FOUND, "{}", res.text());
}

use crate::db::routes as rdb;
/// An app-dev node with an active role, online when `online`, reachable at `host`.
async fn dev_node(name: &str, host: &str, online: bool) {
    db::insert_node(name, host, &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::set_role(name, "app-dev", "active", Utc::now())
        .await
        .unwrap();
    if online {
        crate::presence::test_seen(name, "0.1.0", Utc::now())
            .await
            .unwrap();
    }
}
async fn post(s: &TestState, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    call(s, Method::POST, uri, body).await
}

#[laravel::test(app = crate::app::testing)]
async fn rename_moves_the_own_route_to_the_new_domain(app: Application) {
    let s = state(&app).await;
    dev_node("dev", "10.9.0.5", true).await;
    let id = instance_on("dev", "shop", "laravel-app", "active").await;
    db::sql("UPDATE instances SET domain = 'shop.orbit' WHERE id = ?1")
        .unwrap()
        .bind(id)
        .update()
        .await
        .unwrap();
    let new = |domain: &str| rdb::NewRoute {
        domain: domain.into(),
        publication: "private".into(),
        node: "dev".into(),
        instance_id: Some(id),
        web_root: None,
        upstream: None,
    };
    let own = rdb::insert(&new("shop.orbit"), Utc::now())
        .await
        .unwrap()
        .unwrap();
    rdb::set_status(own, "active", Utc::now()).await.unwrap();
    rdb::insert(&new("taken.orbit"), Utc::now()).await.unwrap();
    let uri = format!("/api/v1/instances/{id}/rename");
    let (status, res) = post(&s, &uri, Some(json!({"domain": "taken.orbit"}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(code(&res), "route.domain_conflict");
    for reserved in [
        "gateway.orbit",
        "reverb.orbit",
        "metrics.orbit",
        "analytics.orbit",
    ] {
        let (status, res) = post(&s, &uri, Some(json!({"domain": reserved}))).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reserved}: {res}");
        assert_eq!(code(&res), "route.domain_conflict", "{reserved}");
    }
    for invalid in ["*.orbit", "*.a.orbit", "localhost"] {
        let (status, res) = post(&s, &uri, Some(json!({"domain": invalid}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{invalid}: {res}");
    }
    let (status, res) = post(&s, &uri, Some(json!({"domain": "Shop2.Orbit"}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "route.update");
    assert_eq!(res["data"]["input"]["domain"], "shop2.orbit");
    assert_eq!(res["data"]["input"]["previous"]["domain"], "shop.orbit");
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
