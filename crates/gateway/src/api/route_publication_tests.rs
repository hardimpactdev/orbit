//! Route publication against an agent that answers every order: which Routes a node's converge sends.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::join_all;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb, routes as rdb};

fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind != action::INSTANCE_SYNC_ENVIRONMENT {
        return Ok(json!({}));
    }

    // The node confirms the keys it applied without returning their values.
    let keys = |field: &str| {
        params[field]
            .as_array()
            .into_iter()
            .flatten()
            .map(|entry| entry["key"].as_str().expect("dotenv edit names a key"))
            .collect::<Vec<_>>()
    };
    Ok(json!({
        "environment": {
            "status": "changed",
            "written": keys("set"),
            "added": [],
            "kept": [],
            "unchanged": [],
            "removed": keys("remove"),
        },
        "restarted": [],
    }))
}

pub(super) async fn route(domain: &str, instance_id: Option<i64>, status: &str) -> i64 {
    let id = rdb::insert(
        &rdb::NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "prod".into(),
            instance_id,
            web_root: None,
            upstream: instance_id.is_none().then(|| "http://10.0.0.9:8080".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    rdb::set_status(id, status, Utc::now()).await.unwrap();
    id
}

/// While instance:clone runs, its production Instance is `creating` and its Route `pending`. Every other converge on the
/// node leaves that Route out and serves the rest.
#[test]
fn a_cloning_production_route_stays_off_other_converges() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        crate::presence::test_seen("prod", "0.1.0", now)
            .await
            .unwrap();
        let i =
            crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "creating")
                .await;
        idb::set_production(i, i, "main", "abc1234", now)
            .await
            .unwrap();
        let cloning = route("shop.orbit", Some(i), "pending").await;
        let docs = route("docs.orbit", None, "active").await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "prod"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let sent: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(sent.len(), 1);
        let ids: Vec<_> = sent[0].params["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ids, vec![docs]);
        assert_eq!(rdb::get(cloning).await.unwrap().unwrap().status, "pending");
    }));
}

fn failing_env_write(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::INSTANCE_SYNC_ENVIRONMENT {
        return Err(orbit_proto::ActionError::coded(
            "instance.environment_write_failed",
            "disk full",
        ));
    }
    answer(kind, params)
}

/// An active, awake development Instance on node `prod` whose own Route serves `shop.orbit`.
pub(super) async fn dev_instance_with_route(agent: &Agent) -> (i64, i64) {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
    db::set_role("prod", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", now)
        .await
        .unwrap();
    let i =
        crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now).await.unwrap();
    idb::rename(i, None, Some("shop.orbit"), now).await.unwrap();
    idb::put_environment(i, "APP_URL", &json!("https://shop.orbit"))
        .await
        .unwrap();
    (i, route("shop.orbit", Some(i), "active").await)
}

fn app_url(i: &idb::Instance) -> &Value {
    &i.environment["APP_URL"]
}

#[derive(Clone, Copy)]
enum InterruptedChange {
    Create,
    Update,
    Target,
}

fn retry_interrupted_change(change: InterruptedChange) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (method, uri, body, id, route_id, before_route, before_instance) =
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&first).await;
            let (method, uri, body, instance, route) = match change {
                InterruptedChange::Create => {
                    let i = dev_instance_without_route(&agent).await;
                    (
                        Method::POST,
                        "/api/v1/routes".into(),
                        json!({"domain": "store.orbit", "instance_id": i}),
                        i,
                        None,
                    )
                }
                InterruptedChange::Update => {
                    let (i, r) = dev_instance_with_route(&agent).await;
                    (
                        Method::PATCH,
                        format!("/api/v1/routes/{r}"),
                        json!({"domain": "store.orbit"}),
                        i,
                        Some(r),
                    )
                }
                InterruptedChange::Target => {
                    let (old, r) = dev_instance_with_route(&agent).await;
                    let project = idb::get(old).await.unwrap().unwrap().project_id;
                    idb::set_status(old, idb::status::FAILED, Utc::now())
                        .await
                        .unwrap();
                    let i = second_dev_instance(project, "replacement", "10.253.0.21").await;
                    (
                        Method::PUT,
                        format!("/api/v1/routes/{r}/target"),
                        json!({"instance_id": i}),
                        i,
                        Some(r),
                    )
                }
            };
            let before_route = match route {
                Some(r) => rdb::get(r).await.unwrap(),
                None => None,
            };
            let before_instance = idb::get(instance).await.unwrap().unwrap();
            // The node accepts Caddy and .env. The Gateway stops after instance.env reaches the node
            // and before the Gateway sees its receipt.
            agent.hold_kind(action::INSTANCE_DEV_ENV);
            let (status, res) = call(&s, method.clone(), &uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            agent.wait_for_held_receipt().await;
            let op = &res["data"];
            (
                method,
                uri,
                body,
                op["id"].as_str().unwrap().to_owned(),
                op["input"]["route_id"].as_i64().unwrap(),
                before_route,
                before_instance,
            )
        }));
    drop(first);
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        crate::operations::resume(&s).await.unwrap();
        let interrupted = finished(&s, &id).await;
        assert_eq!(interrupted["status"], "failed");
        assert_eq!(interrupted["error"], crate::operations::interrupt::ERROR);
        assert!(agent.resent().is_empty());
        let route = rdb::get(route_id).await.unwrap().unwrap();
        if let Some(before) = before_route {
            assert_eq!(route, before);
        } else {
            assert_eq!(route.status, "failed");
            assert_eq!(route.domain, "store.orbit");
            assert_eq!(route.instance_id, Some(before_instance.id));
        }
        let instance = idb::get(before_instance.id).await.unwrap().unwrap();
        assert_eq!(instance.domain, before_instance.domain);
        assert_eq!(instance.environment, before_instance.environment);

        crate::presence::test_seen("prod", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (status, retry) = call(&s, method, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{retry}");
        let retry_id = retry["data"]["id"].as_str().unwrap();
        assert_ne!(retry_id, id);
        assert_eq!(retry["data"]["input"]["route_id"], route_id);
        let done = finished(&s, retry_id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");
        if matches!(change, InterruptedChange::Target) {
            assert_eq!(done["result"]["changed"], true);
        }
        let runs = agent.runs();
        let retry_runs: Vec<_> = runs
            .iter()
            .filter(|r| r.order.starts_with(retry_id))
            .collect();
        assert_eq!(
            retry_runs
                .iter()
                .map(|r| r.kind.as_str())
                .collect::<Vec<_>>(),
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
            ]
        );
        let domain = if matches!(change, InterruptedChange::Target) {
            "shop.orbit"
        } else {
            "store.orbit"
        };
        assert_eq!(retry_runs[0].params["sites"][0]["domain"], domain);
        assert_eq!(retry_runs[0].params["sites"][0]["instance_id"], instance.id);
        assert_eq!(
            retry_runs[1].params["set"][0]["value"],
            format!("https://{domain}")
        );
        assert_eq!(retry_runs[2].params["domain"], domain);
        let route = rdb::get(route_id).await.unwrap().unwrap();
        assert_eq!(route.domain, domain);
        assert_eq!(route.status, "active");
        assert_eq!(route.instance_id, Some(instance.id));
        let instance = idb::get(instance.id).await.unwrap().unwrap();
        assert_eq!(instance.domain.as_deref(), Some(domain));
        assert_eq!(app_url(&instance), &json!(format!("https://{domain}")));
    }));
}

#[test]
fn an_interrupted_route_create_leaves_instance_rows_and_retries_all_node_work() {
    retry_interrupted_change(InterruptedChange::Create);
}

#[test]
fn an_interrupted_route_update_leaves_rows_and_retries_all_node_work() {
    retry_interrupted_change(InterruptedChange::Update);
}

#[test]
fn an_interrupted_route_target_set_leaves_rows_and_retries_all_node_work() {
    retry_interrupted_change(InterruptedChange::Target);
}

#[test]
fn rollback_restores_the_dev_env_saved_for_wake() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        if kind == action::INSTANCE_DEV_ENV && params["domain"] == "store.orbit" {
            return Err("dev env failed after saving the domain".into());
        }
        answer(kind, params)
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        idb::set_power(i, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        let runs = agent.runs();
        assert!(
            runs.iter()
                .all(|r| r.kind != action::INSTANCE_SYNC_ENVIRONMENT)
        );
        let saved: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::INSTANCE_DEV_ENV)
            .map(|r| &r.params["domain"])
            .collect();
        assert_eq!(saved, [&json!("store.orbit"), &json!("shop.orbit")]);
    }));
}

/// A new domain becomes the Instance's APP_URL: stored, and written to its `.env` after Caddy serves the new name.
#[test]
fn a_domain_change_writes_the_new_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let uri = format!("/api/v1/routes/{r}");
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        let kinds: Vec<_> = agent.runs().iter().map(|r| r.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
            ]
        );
        let sync = &agent.runs()[1];
        assert_eq!(
            sync.params["set"],
            json!([{"key": "APP_URL", "value": "https://store.orbit"}])
        );
        // The container's instance.env follows the new domain.
        assert_eq!(
            agent.runs()[2].params,
            json!({"instance_id": i, "domain": "store.orbit", "dev_servers": []})
        );
        let instance = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&instance), "https://store.orbit");
        assert_eq!(instance.domain.as_deref(), Some("store.orbit"));

        // Only a new domain changes APP_URL: a publication change writes nothing to the Instance.
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"publication": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], Value::Null);
        assert_eq!(agent.runs().len(), 4);
    }));
}

/// instance:rename of a domain goes through route:update, so it refuses an own Route that is not active, as
/// route:update does, and leaves the Instance, its Route and its `.env` as they were.
#[test]
fn a_rename_refuses_an_own_route_that_is_not_active() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        for status in ["failed", "pending"] {
            rdb::set_status(r, status, Utc::now()).await.unwrap();
            let (code, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{i}/rename"),
                Some(json!({"domain": "store.orbit"})),
            )
            .await;
            assert_eq!(code, StatusCode::CONFLICT, "{status}: {res}");
            assert_eq!(res["error"]["code"], "route.target_conflict", "{status}");
        }
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");
        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");
        assert!(agent.runs().is_empty(), "nothing reaches the node");
    }));
}

/// A failed APP_URL write puts the Route, the Instance's domain and its APP_URL back, and serves the old name again.
#[test]
fn a_failed_app_url_write_puts_the_route_back() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (i, r) = dev_instance_with_route(&agent).await;
        let uri = format!("/api/v1/routes/{r}");
        let (status, res) = call(
            &s,
            Method::PATCH,
            &uri,
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");
        let instance = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&instance), "https://shop.orbit");
        assert_eq!(instance.domain.as_deref(), Some("shop.orbit"));
        let kinds: Vec<_> = agent.runs().iter().map(|r| r.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        // The rollback writes the previous APP_URL back; here the node refuses that write too.
        assert_eq!(
            agent.runs()[3].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );
        assert!(
            done.to_string()
                .contains("writing the previous APP_URL back failed too"),
            "{done}"
        );
    }));
}

/// A failed route:update restores the APP_URL the Instance stored before, not `https://<old domain>`: a customized
/// value comes back verbatim, and an Instance that stored none loses the line the forward write added.
#[test]
fn a_failed_update_restores_the_previous_app_url() {
    for before in [Some("https://shop.orbit/app"), None] {
        let dir = tempfile::tempdir().unwrap();
        let key = Encrypter::generate_key(Cipher::Aes256Cbc);
        let agent = Agent::new(failing_env_write);
        let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let (i, r) = dev_instance_with_route(&agent).await;
            match before {
                Some(url) => idb::put_environment(i, "APP_URL", &json!(url))
                    .await
                    .unwrap(),
                None => idb::delete_environment(i, "APP_URL").await.unwrap(),
            }
            let (status, res) = call(
                &s,
                Method::PATCH,
                &format!("/api/v1/routes/{r}"),
                Some(json!({"domain": "store.orbit"})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");

            let instance = idb::get(i).await.unwrap().unwrap();
            assert_eq!(instance.domain.as_deref(), Some("shop.orbit"));
            assert_eq!(
                instance.environment.get("APP_URL").and_then(Value::as_str),
                before
            );
            let rollback = &agent.runs()[3];
            assert_eq!(rollback.kind, action::INSTANCE_SYNC_ENVIRONMENT);
            match before {
                Some(url) => assert_eq!(
                    rollback.params["set"],
                    json!([{"key": "APP_URL", "value": url}])
                ),
                None => assert_eq!(rollback.params["remove"][0]["key"], "APP_URL"),
            }
        }));
    }
}

/// When the `.env` write succeeds but the dev server fails to restart for the new domain, the rollback writes the
/// restored APP_URL to the `.env` again, so it never names a domain without a Route.
#[test]
fn a_route_rollback_writes_the_restored_app_url_back() {
    // The dev server fails to restart once instance.env names the new domain.
    fn failing_render(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        match kind {
            action::INSTANCE_DEV_ENV if params["domain"] == "new.shop.orbit" => Err(
                orbit_proto::ActionError::coded("instance.exec_failed", "vp dev exited"),
            ),
            _ => answer(kind, params),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_render);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;
        idb::put_environment(i, "APP_URL", &json!("https://old.orbit"))
            .await
            .unwrap();
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();
        let env_writes = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
                .map(|r| r.params["set"][0]["value"].clone())
                .collect::<Vec<_>>()
        };

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "new.shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(
            done["error"]
                .as_str()
                .is_some_and(|error| error.contains("vp dev exited")),
            "{done}"
        );
        assert!(
            !done.to_string().contains("failed too"),
            "the write back succeeded: {done}"
        );
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(app_url(&inst), "https://old.orbit");
        assert_eq!(
            env_writes(),
            [json!("https://new.shop.orbit"), json!("https://old.orbit")]
        );
    }));
}

/// A dev Instance created without a domain stores no `APP_URL`. When its route:create fails after the `.env` write, the
/// rollback removes the line the forward write put there, so `.env` keeps no withdrawn domain.
#[test]
fn a_route_rollback_without_a_previous_app_url_removes_the_line() {
    fn failing_render(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        match kind {
            action::INSTANCE_DEV_ENV if params["domain"] == "new.shop.orbit" => Err(
                orbit_proto::ActionError::coded("instance.exec_failed", "vp dev exited"),
            ),
            _ => answer(kind, params),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_render);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;
        let vp = db::processes::insert_process(
            &db::processes::NewProcess {
                node: "prod".into(),
                instance_id: Some(i),
                project_process_id: None,
                name: "vp-dev".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                                         "--base=/__orbit/vite/"],
                             "preset": "vp-dev", "preset_version": 1})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::processes::set_state(vp.id, "active", None, Some("active"), Utc::now())
            .await
            .unwrap();

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "new.shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(
            done["error"]
                .as_str()
                .is_some_and(|error| error.contains("vp dev exited")),
            "{done}"
        );
        assert!(!done.to_string().contains("failed too"), "{done}");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.environment.get("APP_URL"), None);

        let writes: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
            .map(|r| r.params)
            .collect();
        assert_eq!(writes.len(), 2, "{writes:?}");
        assert_eq!(
            writes[0]["set"],
            json!([{"key": "APP_URL", "value": "https://new.shop.orbit"}])
        );
        assert_eq!(writes[1]["set"], json!([]));
        assert_eq!(
            writes[1]["remove"],
            json!([{
                "key": "APP_URL",
                "fingerprint": crate::operations::attach::fingerprint("APP_URL", "https://new.shop.orbit"),
            }])
        );
    }));
}

/// A production Instance that stores no `APP_URL`: the rollback renders its live release's `.env` whole from the
/// restored store, so the withdrawn domain's line goes with it.
#[test]
fn a_production_route_rollback_without_a_previous_app_url_renders_no_line() {
    fn failing_release_env(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        match kind {
            action::INSTANCE_RELEASE_ENVIRONMENT
                if params["environment"]
                    .as_str()
                    .is_some_and(|e| e.contains("APP_URL=https://shop.example.com")) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "instance.release_environment_failed",
                    "disk full",
                ))
            }
            _ => answer(kind, params),
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_release_env);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        db::set_role("prod", "app-prod", "active", now)
            .await
            .unwrap();
        db::record_seal_key("prod", &agent.seal_key("prod"))
            .await
            .unwrap();
        crate::presence::test_seen("prod", "0.1.0", now)
            .await
            .unwrap();
        let i = crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active")
            .await;
        idb::set_production(i, i, "main", "abc1234", now)
            .await
            .unwrap();
        idb::set_release(
            i,
            &idb::Release {
                container: Some("orbit-shop"),
                address: Some("10.253.0.40"),
                live: Some("20261208000000"),
                old: None,
                artifact: None,
            },
            now,
        )
        .await
        .unwrap();
        idb::put_environment(i, "APP_KEY", &json!("base64:k"))
            .await
            .unwrap();

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.example.com", "publication": "public", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");
        assert!(!done.to_string().contains("failed too"), "{done}");

        let renders: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_RELEASE_ENVIRONMENT)
            .map(|r| r.params["environment"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(renders.len(), 2, "{renders:?}");
        assert!(!renders[1].contains("APP_URL"), "{}", renders[1]);
        assert!(renders[1].contains("APP_KEY=base64:k"));
    }));
}

/// Parallel route:create calls on one node are all admitted and run side by side. Each converge names the Routes the
/// others publish in `keep`, so applying the converges in the order the node got them leaves every Route served.
#[test]
fn parallel_route_creates_run_side_by_side_and_the_node_serves_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "prod", "10.0.0.7", &["app-dev"]).await;

        let total = 8usize;
        let responses = join_all((0..total).map(|i| {
            let s = s.clone();
            async move {
                call(
                    &s,
                    Method::POST,
                    "/api/v1/routes",
                    Some(json!({
                        "domain": format!("r{i}.orbit"),
                        "node": "prod",
                        "upstream": "http://10.0.0.9:8080",
                    })),
                )
                .await
            }
        }))
        .await;
        for (status, body) in &responses {
            assert_eq!(*status, StatusCode::ACCEPTED, "{body}");
        }
        for (_, body) in &responses {
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
        let stored = rdb::list(Some("prod"), None, None, 100).await.unwrap();
        assert_eq!(stored.len(), total);
        assert!(stored.iter().all(|r| r.status == "active"), "{stored:?}");

        // The node's rule: it serves the sites sent, and keeps the kept ones as it serves them.
        let mut served: BTreeSet<String> = BTreeSet::new();
        let mut by_id = std::collections::BTreeMap::new();
        for run in agent
            .runs()
            .iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
        {
            let keep: Vec<i64> = run.params["keep"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_i64().unwrap())
                .collect();
            by_id.retain(|id: &i64, _: &mut String| keep.contains(id));
            for site in run.params["sites"].as_array().unwrap() {
                by_id.insert(
                    site["id"].as_i64().unwrap(),
                    site["domain"].as_str().unwrap().to_owned(),
                );
            }
            served = by_id.values().cloned().collect();
        }
        let expected: BTreeSet<String> = stored.into_iter().map(|r| r.domain).collect();
        assert_eq!(served, expected);
    }));
}

/// Another Operation on the same Route is refused (`409 operation.target_busy`); an Operation on another Route of the
/// node is admitted, and its converge keeps the busy Route as the node serves it.
///
/// The busy update waits after its own converge, at its `.env` write: one send to a node runs at a time, so the other
/// converge can only be planned once the update's converge is done, and the update must still hold its Route then.
#[test]
fn a_busy_route_refuses_only_its_own_operations() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (_, a) = dev_instance_with_route(&agent).await;

        // An update of `a` converges, then waits at its Instance's `.env` write.
        agent.hold_kind(action::INSTANCE_SYNC_ENVIRONMENT);
        let (status, update) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{a}"),
            Some(json!({"domain": "c.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{update}");
        wait_pending(&agent, 1).await;
        let id = update["data"]["id"].as_str().unwrap();
        let checkpoints: i64 = db::sql("SELECT COUNT(*) FROM operation_steps WHERE operation = ?1")
            .unwrap()
            .bind(id)
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            checkpoints, 0,
            "an in-flight Route update has no resume steps"
        );
        let (status, busy) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{a}"),
            Some(json!({"domain": "d.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(busy["error"]["code"], "operation.target_busy", "{busy}");

        // Another Route of the node goes ahead while `a` is still busy, and its converge leaves `a` to its update.
        let (status, other) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "b.orbit", "node": "prod", "upstream": "http://10.0.0.9:8080"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{other}");
        let done = finished(&s, other["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        s.bus.release_held();
        let done = finished(&s, update["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converges: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .collect();
        assert_eq!(converges.len(), 2, "{converges:?}");
        let b_converge = &converges[1];
        let domains: Vec<_> = b_converge.params["sites"]
            .as_array()
            .unwrap()
            .iter()
            .map(|site| site["domain"].clone())
            .collect();
        assert!(domains.contains(&json!("b.orbit")), "{domains:?}");
        assert!(
            !domains.contains(&json!("shop.orbit")) && !domains.contains(&json!("c.orbit")),
            "{domains:?}"
        );
        assert_eq!(b_converge.params["keep"], json!([a]));
        assert_eq!(rdb::get(a).await.unwrap().unwrap().domain, "c.orbit");
    }));
}

async fn online_node(agent: &Agent, name: &str, host: &str, roles: &[&str]) {
    let now = Utc::now();
    db::insert_node(name, host, &[], now).await.unwrap();
    for role in roles {
        db::set_role(name, role, "active", now).await.unwrap();
    }
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
}

async fn wait_pending(agent: &Agent, expected: usize) {
    for _ in 0..200 {
        if agent.pending_count() >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!(
        "timed out waiting for {expected} pending orders (got {})",
        agent.pending_count()
    );
}

fn instance_agent_answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    match kind {
        action::INSTANCE_CREATE => Ok(json!({
            "container": "instance-10",
            "address": "10.253.0.10",
            "branch": "main",
            "commit": "abc1234",
            "conn": {"environment_id": "env-1"},
            "volume": "vol-1",
        })),
        action::INSTANCE_SOURCE_READ => Ok(json!({
            "dirty": false,
            "branch": "main",
            "commit": "abc1234",
        })),
        action::INSTANCE_TRANSFER_EXPORT => Ok(json!({
            "sha256": "deadbeef",
            "bytes": 1024,
        })),
        action::INSTANCE_TRANSFER_IMPORT => Ok(json!({
            "container": "instance-20",
            "address": "10.253.1.20",
        })),
        _ => answer(kind, params),
    }
}

/// A deploy holds no Route of its node: while the agent still deploys, an Instance create with a
/// Route and a Route converge on the same node are admitted.
#[test]
fn a_long_deploy_holds_no_route_on_its_node() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each created container gets its own name and address.
    let agent = Agent::new(|kind, params| {
        if kind == action::INSTANCE_CREATE {
            let id = params["instance_id"].as_i64().unwrap_or(0);
            return Ok(json!({
                "container": format!("instance-{id}"),
                "address": format!("10.253.0.{}", 10 + id),
                "branch": "main",
                "commit": "abc1234",
                "conn": {"environment_id": format!("env-{id}")},
                "volume": format!("vol-{id}"),
            }));
        }
        instance_agent_answer(kind, params)
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "dev", "10.0.0.5", &["app-dev"]).await;
        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "shop",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/shop.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
        let (st, op) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{op}");
        let dev_id = op["data"]["input"]["instance_id"].as_i64().unwrap();
        let done = finished(&s, op["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({
                "slug": "blog",
                "type": "laravel-app",
                "repository_url": "https://github.com/acme/blog.git",
                "root": "public",
                "default_branch": "main",
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED, "{res}");
        agent.hold_kind(action::INSTANCE_DEPLOY);
        let (st, deploy) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{dev_id}/deploy"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{deploy}");
        wait_pending(&agent, 1).await;

        let (st, create) = call(
            &s,
            Method::POST,
            "/api/v1/instances",
            Some(json!({"project": "blog", "node": "dev", "name": "default", "domain": "blog.orbit"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{create}");
        let done = finished(&s, create["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let (st, converge) = call(
            &s,
            Method::POST,
            "/api/v1/routes/converge",
            Some(json!({"node": "dev"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{converge}");
        let done = finished(&s, converge["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(agent.pending_count(), 1, "the deploy is still running");
        s.bus.release_held();
        let done = finished(&s, deploy["data"]["id"].as_str().unwrap()).await;
        assert_ne!(done["status"], "running", "{done}");
    }));
}

async fn second_dev_instance(project_id: i64, name: &str, address: &str) -> i64 {
    let now = Utc::now();
    let second = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "prod".into(),
            name: name.into(),
            branch: Some(name.into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_container(second.id, "instance-2", address, name, "abc1234", now)
        .await
        .unwrap();
    idb::set_status(second.id, idb::status::ACTIVE, now)
        .await
        .unwrap();
    idb::set_power(second.id, idb::power::AWAKE, now)
        .await
        .unwrap();
    second.id
}

/// A Route change and an Operation on an Instance it touches hold each other: route:create, route:update, target:set
/// (on the new and on the previous Instance) and route:destroy refuse while a deploy or another Instance Operation
/// runs, and a deploy refuses while a Route change of its Instance runs.
#[test]
fn route_changes_and_instance_operations_hold_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;
        let hold = async |kind: &str, instance: i64| {
            crate::operations::record("prod", kind, json!({"instance_id": instance}))
                .await
                .unwrap()
        };
        let release = async |op: db::Operation| {
            let mut done = op;
            done.status = db::Status::Succeeded;
            done.finished_at = Some(Utc::now());
            db::finish_operation(&done).await.unwrap();
        };
        let refused = |status: StatusCode, res: &Value, what: &str| {
            assert_eq!(status, StatusCode::CONFLICT, "{what}: {res}");
            assert_eq!(res["error"]["code"], "operation.target_busy", "{what}");
        };

        // A deploy of the Instance runs: its Route keeps its domain.
        let deploy = hold("instance.deploy", first).await;
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        refused(status, &res, "route:update");
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{first}/rename"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        release(deploy).await;
        assert_eq!(rdb::get(r).await.unwrap().unwrap().domain, "shop.orbit");

        // route:create refuses a busy target Instance.
        let busy = hold("env.sync", second).await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "other.orbit", "instance_id": second})),
        )
        .await;
        refused(status, &res, "route:create");
        assert!(rdb::by_domain("other.orbit").await.unwrap().is_none());

        // target:set refuses a busy new target and a busy previous Instance.
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let target = format!("/api/v1/routes/{r}/target");
        let (status, res) = call(
            &s,
            Method::PUT,
            &target,
            Some(json!({"instance_id": second})),
        )
        .await;
        refused(status, &res, "target:set, new target busy");
        release(busy).await;
        let busy = hold("instance.sleep", first).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &target,
            Some(json!({"instance_id": second})),
        )
        .await;
        refused(status, &res, "target:set, previous Instance busy");

        // route:destroy refuses while its Instance is busy.
        let (status, res) = call(&s, Method::DELETE, &format!("/api/v1/routes/{r}"), None).await;
        refused(status, &res, "route:destroy");
        release(busy).await;
        assert_eq!(rdb::get(r).await.unwrap().unwrap().instance_id, Some(first));
        assert!(agent.runs().is_empty(), "nothing reached the node");

        // A Route change holds the Instance it serves: its Operation names the Instance, and a deploy refuses.
        idb::set_status(first, idb::status::ACTIVE, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{r}"),
            Some(json!({"publication": "public"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["instance_id"], first);
        finished(&s, res["data"]["id"].as_str().unwrap()).await;
        for kind in [
            "route.create",
            "route.update",
            "route.target_set",
            "route.destroy",
        ] {
            assert!(
                crate::operations::instances::holding_kinds().contains(&kind),
                "{kind}"
            );
            let route_op = hold(kind, first).await;
            let (status, res) = call(
                &s,
                Method::POST,
                &format!("/api/v1/instances/{first}/deploy"),
                None,
            )
            .await;
            refused(status, &res, kind);
            release(route_op).await;
        }
    }));
}

/// A permitted target_set updates the new target's domain and APP_URL and writes `.env`.
#[test]
fn target_set_updates_new_target_domain_and_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;

        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{r}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["changed"], true, "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(
            rdb::get(r).await.unwrap().unwrap().instance_id,
            Some(second)
        );
        let inst = idb::get(second).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
            ]
        );
        assert_eq!(
            agent.runs()[1].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );
    }));
}

/// If writing APP_URL fails during target_set, the Route target, the new Instance's domain/APP_URL,
/// and Caddy are all restored.
#[test]
fn target_set_rolls_back_when_app_url_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let (first, r) = dev_instance_with_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        idb::set_status(first, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let second = second_dev_instance(project_id, "replacement", "10.253.0.21").await;

        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{r}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(r).await.unwrap().unwrap().instance_id, Some(first));
        let inst = idb::get(second).await.unwrap().unwrap();
        assert_eq!(inst.domain, None);
        assert_eq!(inst.environment.get("APP_URL"), None);

        // The new target stored no APP_URL: the rollback removes the line the forward write added.
        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
            ]
        );
        assert_eq!(agent.runs()[3].params["remove"][0]["key"], "APP_URL");
    }));
}

async fn dev_instance_without_route(agent: &Agent) -> i64 {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
    db::set_role("prod", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    crate::presence::test_seen("prod", "0.1.0", now)
        .await
        .unwrap();
    let i =
        crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now).await.unwrap();
    i
}

/// Creating a Route for an Instance without a domain sets instances.domain and APP_URL and writes
/// `.env`, so instance:show and instance:rename work afterwards.
#[test]
fn route_create_records_instance_domain_and_writes_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let (status, shown) = call(&s, Method::GET, &format!("/api/v1/instances/{i}"), None).await;
        assert_eq!(status, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["domain"], "shop.orbit");
        assert_eq!(shown["data"]["url"], "https://shop.orbit");

        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
            ]
        );
        assert_eq!(
            agent.runs()[1].params["set"],
            json!([{"key": "APP_URL", "value": "https://shop.orbit"}])
        );

        // instance:rename now sees the Route domain instead of 409 instance.rename_unsupported.
        let (status, rename_res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{i}/rename"),
            Some(json!({"domain": "store.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{rename_res}");
        let rename_done = finished(&s, rename_res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(rename_done["status"], "succeeded", "{rename_done}");
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );
    }));
}

/// If writing APP_URL fails during route:create, the Route is marked failed and withdrawn from
/// Caddy, and the Instance's domain and APP_URL are restored.
#[test]
fn route_create_rolls_back_when_app_url_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(done.to_string().contains("route.app_url_failed"), "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "failed");
        let inst = idb::get(i).await.unwrap().unwrap();
        assert_eq!(inst.domain, None);
        assert_eq!(inst.environment.get("APP_URL"), None);

        // The forward write may have reached `.env`, so the rollback removes its line (and fails the same way here).
        assert!(done.to_string().contains("failed too"), "{done}");
        let kinds: Vec<_> = agent.runs().iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
            ]
        );
    }));
}

/// A failed `route:create` for an active Instance (whether Caddy converge or APP_URL write failed)
/// leaves the Route `failed`, and `route:destroy` removes it so the Instance can take a new Route.
/// A `pending` Route of an active Instance (when no Operation holds it) can also be
/// destroyed, while an `active` Route of an active Instance is still refused.
#[test]
fn failed_route_create_for_active_instance_can_be_destroyed_and_recreated() {
    fn fail_shop_converge(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if kind == action::ROUTE_CADDY_CONVERGE
            && params["sites"]
                .as_array()
                .is_some_and(|s| s.iter().any(|site| site["domain"] == "shop.orbit"))
        {
            return Err("caddy validation failed".into());
        }
        answer(kind, params)
    }

    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(fail_shop_converge);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let i = dev_instance_without_route(&agent).await;

        // 1. Initial route:create fails on Caddy converge -> Route is `failed`.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "failed");

        // 2. route:destroy removes the failed Route even though its Instance is active.
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{route_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(rdb::get(route_id).await.unwrap().is_none());

        // 3. A pending Route of an active Instance (with no running publication) can also go.
        let pending_id = route("pending.orbit", Some(i), "pending").await;
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{pending_id}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(rdb::get(pending_id).await.unwrap().is_none());

        // 4. The Instance and domain are free again: a new route:create succeeds.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": i})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let new_route_id = res["data"]["input"]["route_id"].as_i64().unwrap();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            rdb::get(new_route_id).await.unwrap().unwrap().status,
            "active"
        );
        assert_eq!(
            idb::get(i).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );

        // 5. Once active, route:destroy refuses to detach the active Instance's Route.
        for body in [None, Some(json!({"force": true}))] {
            let (status, res) = call(
                &s,
                Method::DELETE,
                &format!("/api/v1/routes/{new_route_id}"),
                body,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{res}");
            assert_eq!(res["error"]["code"], "route.target_conflict");
        }
    }));
}

/// An identical `route:create` after a failed create restarts the same Route, holds it, re-runs
/// converge and APP_URL sync, and activates it — also after a Gateway
/// restart and for custom proxy Routes.
#[test]
fn identical_route_create_restarts_failed_route_and_activates_it() {
    use std::sync::atomic::{AtomicBool, Ordering};

    static FAILING: AtomicBool = AtomicBool::new(true);
    fn maybe_fail(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
        if !FAILING.load(Ordering::SeqCst) {
            return answer(kind, params);
        }
        if kind == action::INSTANCE_SYNC_ENVIRONMENT {
            return Err(orbit_proto::ActionError::coded(
                "instance.environment_write_failed",
                "disk full",
            ));
        }
        if kind == action::ROUTE_CADDY_CONVERGE
            && params["sites"]
                .as_array()
                .is_some_and(|s| s.iter().any(|site| site["domain"] == "proxy.orbit"))
        {
            return Err("caddy reload failed".into());
        }
        answer(kind, params)
    }

    FAILING.store(true, Ordering::SeqCst);
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(maybe_fail);

    // Gateway #1: APP_URL write fails and rolls back, leaving the Route `failed`.
    let (inst_id, route_id, proxy_id) = {
        let app = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            let i = dev_instance_without_route(&agent).await;

            // App Route fails during APP_URL write and rolls back to `failed`.
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({"domain": "shop.orbit", "instance_id": i})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let r_id = res["data"]["input"]["route_id"].as_i64().unwrap();
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(rdb::get(r_id).await.unwrap().unwrap().status, "failed");
            assert_eq!(idb::get(i).await.unwrap().unwrap().domain, None);

            // Custom proxy Route fails on converge -> `failed`.
            let (status, res) = call(
                &s,
                Method::POST,
                "/api/v1/routes",
                Some(json!({
                    "domain": "proxy.orbit",
                    "node": "prod",
                    "upstream": "http://10.0.0.9:8080",
                })),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            let p_id = res["data"]["input"]["route_id"].as_i64().unwrap();
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(rdb::get(p_id).await.unwrap().unwrap().status, "failed");

            (i, r_id, p_id)
        }))
    };

    // Gateway #2 boots on the same SQLite DB after the node issue is resolved.
    let runs_before = agent.runs().len();
    FAILING.store(false, Ordering::SeqCst);
    let app2 = crate::app::testing_on(&db_path, &key, Arc::clone(&agent));
    laravel::testing::__run(app2.scope(async || {
        let s = state(&app2).await;
        crate::presence::test_seen("prod", "0.1.0", Utc::now())
            .await
            .unwrap();

        // Hold the agent while the restarted create runs.
        agent.hold(true);
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": inst_id})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(
            res["data"]["input"]["route_id"].as_i64(),
            Some(route_id),
            "identical retry must restart the existing failed Route"
        );
        wait_pending(&agent, 1).await;

        // While the restarted create runs, a Route of another domain on the node is admitted beside it.
        let (other_status, other_res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "other.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(other_status, StatusCode::ACCEPTED, "{other_res}");

        s.bus.release_held();
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["app_url_written"], true, "{done}");

        assert_eq!(rdb::get(route_id).await.unwrap().unwrap().status, "active");
        let inst = idb::get(inst_id).await.unwrap().unwrap();
        assert_eq!(inst.domain.as_deref(), Some("shop.orbit"));
        assert_eq!(app_url(&inst), "https://shop.orbit");

        let other = finished(&s, other_res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(other["status"], "succeeded", "{other}");
        let all_runs = agent.runs();
        // The other Route's converge keeps the restarted one, which its own create publishes.
        let restart_runs: Vec<_> = all_runs[runs_before..]
            .iter()
            .filter(|run| !run.params.to_string().contains("other.orbit"))
            .collect();
        let kinds: Vec<_> = restart_runs.iter().map(|run| run.kind.clone()).collect();
        assert_eq!(
            kinds,
            [
                action::ROUTE_CADDY_CONVERGE,
                action::INSTANCE_SYNC_ENVIRONMENT,
                action::INSTANCE_DEV_ENV
            ]
        );
        let sites = restart_runs[0].params["sites"].as_array().unwrap();
        assert!(
            sites.iter().any(|site| site["id"] == route_id),
            "restarted Route must be included in converge sites: {sites:?}"
        );

        // Identical retry of the failed custom proxy Route also restarts and activates it.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "proxy.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080/",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["input"]["route_id"].as_i64(), Some(proxy_id));
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(rdb::get(proxy_id).await.unwrap().unwrap().status, "active");
    }));
}

/// After a failed create, conflicting creates follow Orbit's rules: a different domain for the same
/// Instance refuses `route.target_conflict`, the same domain with different intent refuses
/// `route.retry_conflict` (same kind) or `route.domain_conflict` (different kind), and `target:set`
/// still refuses failed Routes until removed with `route:destroy`.
#[test]
fn different_route_create_after_failed_create_follows_orbit_rules() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let first = dev_instance_without_route(&agent).await;
        let project_id = idb::get(first).await.unwrap().unwrap().project_id;
        let second = second_dev_instance(project_id, "other", "10.253.0.21").await;
        let third = second_dev_instance(project_id, "third", "10.253.0.22").await;

        let failed_route = route("shop.orbit", Some(first), "failed").await;
        let active_route = route("third.orbit", Some(third), "active").await;

        // 1. Different domain for the same Instance -> 409 route.target_conflict (domain stays free).
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");
        assert!(!rdb::domain_taken("store.orbit", None).await.unwrap());

        // 2. Same domain, different publication -> 409 route.retry_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "publication": "public", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.retry_conflict");

        // 3. Same domain, different Instance -> 409 route.retry_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "shop.orbit", "instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.retry_conflict");

        // 4. Same domain, different kind (custom proxy vs app Route) -> 409 route.domain_conflict.
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "shop.orbit",
                "node": "prod",
                "upstream": "http://10.0.0.9:8080",
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.domain_conflict");

        // 5. target:set refuses retargeting a failed Route, and refuses assigning an Instance that
        //    already holds a failed Route.
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{failed_route}/target"),
            Some(json!({"instance_id": second})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");

        idb::set_status(third, idb::status::FAILED, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/routes/{active_route}/target"),
            Some(json!({"instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.target_conflict");

        // 6. Destroying the failed Route unblocks creating a different domain for `first`.
        let (status, res) = call(
            &s,
            Method::DELETE,
            &format!("/api/v1/routes/{failed_route}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": "store.orbit", "instance_id": first})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            idb::get(first).await.unwrap().unwrap().domain.as_deref(),
            Some("store.orbit")
        );
    }));
}

/// A rename rewrites the awake container's instance.env and restarts its dev server, without rendering a unit; a
/// sleeping container gets the file on its wake, before visitors reach it.
#[test]
fn a_rename_rewrites_instance_env_and_a_sleeping_instance_gets_it_on_wake() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| match kind {
        action::PROCESS_CREATE => Ok(json!({"state": "active", "changed": true})),
        _ => answer(kind, params),
    });
    let app = crate::app::testing_on(&dir.path().join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "10.0.0.8", &[], now).await.unwrap();
        db::set_role("dev", "app-dev", "active", now).await.unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        crate::presence::test_seen("dev", "0.1.0", now)
            .await
            .unwrap();
        let def =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", "active").await;
        let def_rec = idb::get(def).await.unwrap().unwrap();
        // Create a copy Instance with domain `feat-a.shop.orbit` and a `vite` preset Process.
        let copy = idb::insert(
            &idb::NewInstance {
                project_id: def_rec.project_id,
                node: "dev".into(),
                name: "feat-a".into(),
                branch: Some("feat-a".into()),
                root: None,
                domain: Some("feat-a.shop.orbit".into()),
                source_instance_id: Some(def),
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        idb::set_status(copy.id, idb::status::ACTIVE, now)
            .await
            .unwrap();
        idb::set_container(copy.id, "c2", "10.253.0.31", "feat-a", "abc1234", now)
            .await
            .unwrap();
        let route_id = rdb::insert(
            &rdb::NewRoute {
                domain: "feat-a.shop.orbit".into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(copy.id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(route_id, "active", now).await.unwrap();
        db::projects::save_project_process(
            &db::projects::ProjectProcess {
                id: "pp-vite".into(),
                project_id: def_rec.project_id,
                name: "vite".into(),
                environments: vec!["development".into()],
                spec: json!({
                    "runtime": "systemd",
                    "preset": "vite",
                    "preset_version": 1,
                    "command": crate::presets::definition_command("vite").unwrap(),
                })
                .as_object()
                .unwrap()
                .clone(),
            },
            now,
        )
        .await
        .unwrap();
        let copy_rec = idb::get(copy.id).await.unwrap().unwrap();
        let proj = db::projects::get_project_by_id(def_rec.project_id)
            .await
            .unwrap()
            .unwrap();
        let plan = crate::operations::processes::plan_instance_processes(
            &crate::operations::processes::InstanceTarget {
                instance_id: copy_rec.id,
                node: "dev".into(),
                project_id: proj.id,
                role: crate::operations::processes::InstanceRole::Copy,
                application: "/srv/workspace".into(),
                clone_source: None,
                for_create: false,
            },
        )
        .await
        .unwrap();
        crate::operations::processes::apply_instance_plan(&plan, &json!([]))
            .await
            .unwrap();
        let vite_id = plan.records[0].id;
        let before = db::processes::get_process(vite_id).await.unwrap().unwrap();
        assert!(
            before.spec.get("environment").is_none(),
            "the stored spec keeps no projected key"
        );

        // Rename the copy Instance from `feat-a.shop.orbit` to `feat-b.shop.orbit`.
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/rename", copy.id),
            Some(json!({"domain": "feat-b.shop.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // The unit stays as it is: the container's instance.env names the new domain, and the vite preset restarts.
        let after = db::processes::get_process(vite_id).await.unwrap().unwrap();
        assert_eq!(after.spec, before.spec);
        assert!(
            !agent
                .runs()
                .iter()
                .any(|r| r.kind == action::PROCESS_CREATE),
            "a domain change renders no unit"
        );
        let dev_envs: Vec<_> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_DEV_ENV)
            .collect();
        assert_eq!(dev_envs.len(), 1);
        assert_eq!(
            dev_envs[0].params,
            json!({"instance_id": copy.id, "domain": "feat-b.shop.orbit",
                   "dev_servers": [{"process_id": vite_id, "name": "vite"}]})
        );

        // Asleep, a rename still sends the file: the node keeps it for the next wake, also a wake on a visit, which
        // runs without the Gateway. A wake through the Gateway carries it too.
        idb::set_power(copy.id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/rename", copy.id),
            Some(json!({"domain": "feat-c.shop.orbit"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let count = |kind: &str| agent.runs().iter().filter(|r| r.kind == kind).count();
        assert_eq!(count(action::INSTANCE_DEV_ENV), 2);
        let pending = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::INSTANCE_DEV_ENV)
            .unwrap();
        assert_eq!(pending.params["domain"], "feat-c.shop.orbit");
        assert_eq!(pending.params["app_url"]["domain"], "feat-c.shop.orbit");
        assert!(
            pending.params["app_url"]["application"]
                .as_str()
                .unwrap()
                .starts_with("/srv/workspace")
        );
        let renamed = idb::get(copy.id).await.unwrap().unwrap();
        assert_eq!(renamed.environment["APP_URL"], "https://feat-c.shop.orbit");
        let (status, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{}/wake", copy.id),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let wake = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::INSTANCE_WAKE)
            .expect("an instance.wake order");
        assert_eq!(
            wake.params["dev_env"],
            json!({"domain": "feat-c.shop.orbit",
                   "dev_servers": [{"process_id": vite_id, "name": "vite"}]})
        );
        assert_eq!(count(action::INSTANCE_DEV_ENV), 2);
    }));
}
