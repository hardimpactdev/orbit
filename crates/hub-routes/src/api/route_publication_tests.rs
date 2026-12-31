//! Route publication against an agent that answers every order: which Routes a node's converge sends.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::join_all;
use laravel::crypt::{Cipher, Encrypter};
use laravel::testing::MakesHttpRequests;
use orbit_proto::{ActionError, action};
use serde_json::{Value, json};

use crate::api::tests::{call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb, routes as rdb};
use orbit_hub_test_support::online_node;
use orbit_hub_test_support::routes::{
    answer, dev_instance_with_route, dev_instance_without_route, route, second_dev_instance,
};

/// While instance:clone runs, its production Instance is `creating` and its Route `pending`. Every other converge on the
/// node leaves that Route out and serves the rest.
#[test]
fn a_cloning_production_route_stays_off_other_converges() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
            orbit_hub_test_support::instance_on("prod", "shop", "laravel-app", "creating").await;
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
    let path = dir.path().join("hub.db");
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
            // The node accepts Caddy and .env. The Hub stops after instance.env reaches the node
            // and before the Hub sees its receipt.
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
        crate::operations::resume(&s, |_, op| panic!("unexpected durable job {}", op.kind))
            .await
            .unwrap();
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// A failed APP_URL write puts the Route, the Instance's domain and its APP_URL back, and serves the old name again.
#[test]
fn a_failed_app_url_write_puts_the_route_back() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
        let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
        let i = orbit_hub_test_support::instance_on("prod", "shop", "laravel-app", "active").await;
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "prod", &["app-dev"]).await;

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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// A permitted target_set updates the new target's domain and APP_URL and writes `.env`.
#[test]
fn target_set_updates_new_target_domain_and_app_url() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// If writing APP_URL fails during route:create, the Route is marked failed and withdrawn from
/// Caddy, and the Instance's domain and APP_URL are restored.
#[test]
fn route_create_rolls_back_when_app_url_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(failing_env_write);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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
/// converge and APP_URL sync, and activates it — also after a Hub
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
    let db_path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(maybe_fail);

    // Hub #1: APP_URL write fails and rolls back, leaving the Route `failed`.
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

    // Hub #2 boots on the same SQLite DB after the node issue is resolved.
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
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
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

/// `mail-dev` brings Caddy, and the node's firewall opens no web port for it.
#[test]
fn a_node_with_only_mail_dev_serves_private_routes_and_no_public_one() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "mail", &["mail-dev"]).await;
        let route = |domain: &str, publication: &str| {
            Some(json!({
                "domain": domain,
                "publication": publication,
                "node": "mail",
                "upstream": "http://10.0.0.9:80",
            }))
        };
        let create = async |body| call(&s, Method::POST, "/api/v1/routes", body).await;

        let (st, res) = create(route("shop.example", "public")).await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.executor_unavailable");

        let (st, res) = create(route("shop.orbit", "private")).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let uri = format!("/api/v1/routes/{}", done["result"]["route"]["id"]);

        let promote = json!({"domain": "shop.example", "publication": "public"});
        let (st, res) = call(&s, Method::PATCH, &uri, Some(promote.clone())).await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.executor_unavailable");

        // With a role that admits public visitors the same request goes through.
        db::set_role("mail", "ingress", "active", Utc::now())
            .await
            .unwrap();
        let (st, res) = call(&s, Method::PATCH, &uri, Some(promote)).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }));
}

#[test]
fn edge_cache_lifecycle_enables_purges_rotates_token_and_disables() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(|kind, params| {
        if kind == action::ROUTE_CACHE_PURGE {
            return Ok(json!({
                "domain": params["domain"],
                "purged": 4,
                "soft": params["soft"],
                "keys": params["keys"],
            }));
        }
        answer(kind, params)
    });
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "edge", &["ingress", "app-dev"]).await;
        online_node(&agent, "web", &["app-dev"]).await;

        // Non-ingress node refuses edge_cache.
        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "no-ingress.example",
                "publication": "public",
                "node": "web",
                "upstream": "https://shop.prod",
                "edge_cache": true,
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.executor_unavailable");

        // Private route or purge_on_deploy without edge_cache returns 422.
        for body in [
            json!({
                "domain": "priv.orbit",
                "publication": "private",
                "node": "edge",
                "upstream": "https://shop.prod",
                "edge_cache": true,
            }),
            json!({
                "domain": "bad.example",
                "publication": "public",
                "node": "edge",
                "upstream": "https://shop.prod",
                "edge_cache": false,
                "edge_cache_purge_on_deploy": true,
            }),
        ] {
            let (st, res) = call(&s, Method::POST, "/api/v1/routes", Some(body.clone())).await;
            assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        }

        // Create an edge-cached public custom proxy Route on `edge`.
        let (st, res) = call(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": "shop.example",
                "publication": "public",
                "node": "edge",
                "upstream": "https://shop.prod",
                "edge_cache": true,
                "edge_cache_purge_on_deploy": false,
            })),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let route_id = done["result"]["route"]["id"].as_i64().unwrap();

        // Caddy converge received the 64-char hex token; Route view & Operation never leak it.
        let converge = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .unwrap();
        let token_v1 = converge.params["sites"][0]["edge_cache"]["purge_token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(token_v1.len(), 64);
        assert!(token_v1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(!done.to_string().contains(&token_v1));

        let (st, shown) = call(&s, Method::GET, &format!("/api/v1/routes/{route_id}"), None).await;
        assert_eq!(st, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["edge_cache"], true);
        assert_eq!(shown["data"]["edge_cache_purge_on_deploy"], false);
        assert_eq!(
            shown["data"]["edge_cache_purge_url"],
            "https://shop.example/_orbit/edge-cache/purge"
        );
        assert!(!shown.to_string().contains(&token_v1));

        // Reading the token returns Cache-Control: no-store and the matching secret.
        let token_resp = s
            .app
            .get(format!("/api/v1/routes/{route_id}/cache/token"))
            .with_ip(crate::api::tests::SERVING_IP)
            .await;
        assert_eq!(token_resp.status(), StatusCode::OK);
        assert_eq!(token_resp.header("cache-control"), Some("no-store"));
        let token_body: Value = serde_json::from_str(&token_resp.text()).unwrap();
        assert_eq!(token_body["data"]["token"], token_v1);
        assert_eq!(
            token_body["data"]["url"],
            "https://shop.example/_orbit/edge-cache/purge"
        );
        assert_eq!(
            token_body["data"]["header"],
            orbit_proto::ingress::EDGE_CACHE_PURGE_TOKEN_HEADER
        );

        // Removing the ingress role is refused while an edge-cached Route lives on `edge`,
        // even though `app-dev` is also active.
        let refusal = db::node_removal::role_refusal("edge", "ingress")
            .await
            .unwrap()
            .expect("ingress removal must be refused");
        assert_eq!(refusal.code, "node.has_routes");

        // Purge dispatches ROUTE_CACHE_PURGE to `edge`.
        let (st, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/routes/{route_id}/cache/purge"),
            Some(json!({"keys": ["entry:/articles"], "soft": true})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["purged"], 4);
        let purge_run = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::ROUTE_CACHE_PURGE)
            .unwrap();
        assert_eq!(purge_run.node, "edge");
        assert_eq!(
            purge_run.params,
            json!({"domain": "shop.example", "keys": ["entry:/articles"], "soft": true})
        );

        // Rotating the token converges Caddy with a fresh token and updates DB without leaking it.
        let (st, res) = call(
            &s,
            Method::POST,
            &format!("/api/v1/routes/{route_id}/cache/token/rotate"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let converge2 = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::ROUTE_CADDY_CONVERGE)
            .unwrap();
        let token_v2 = converge2.params["sites"][0]["edge_cache"]["purge_token"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_ne!(token_v2, token_v1);
        assert!(!done.to_string().contains(&token_v2));
        let (st, read_v2) = call(
            &s,
            Method::GET,
            &format!("/api/v1/routes/{route_id}/cache/token"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{read_v2}");
        assert_eq!(read_v2["data"]["token"], token_v2);

        // Upstream-only PATCH while edge_cache stays enabled uses fast route.caddy_switch.
        let (st, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{route_id}"),
            Some(json!({"upstream": "https://other.prod"})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            agent.runs().last().unwrap().kind,
            action::ROUTE_CADDY_SWITCH
        );

        // Disabling edge_cache triggers full converge without edge_cache and clears the token.
        let (st, res) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/routes/{route_id}"),
            Some(json!({"edge_cache": false})),
        )
        .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{res}");
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let final_converge = agent.runs().last().unwrap().clone();
        assert_eq!(final_converge.kind, action::ROUTE_CADDY_CONVERGE);
        assert!(
            final_converge.params["sites"][0]
                .get("edge_cache")
                .is_none()
        );

        let (st, err) = call(
            &s,
            Method::GET,
            &format!("/api/v1/routes/{route_id}/cache/token"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{err}");
        assert_eq!(err["error"]["code"], "route.edge_cache_disabled");

        let (st, err) = call(
            &s,
            Method::POST,
            &format!("/api/v1/routes/{route_id}/cache/purge"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{err}");
        assert_eq!(err["error"]["code"], "route.edge_cache_disabled");

        // Now ingress can be removed since app-dev remains and no edge-cached routes exist.
        assert!(
            db::node_removal::role_refusal("edge", "ingress")
                .await
                .unwrap()
                .is_none()
        );
    }));
}

/// A rotation the node refuses keeps the token it serves, and the next one replaces it.
#[test]
fn a_failed_token_rotation_keeps_the_token_and_can_be_retried() {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let failing = Arc::new(AtomicBool::new(false));
    let fails = Arc::clone(&failing);
    let agent = Agent::new(move |kind, params| {
        if kind == action::ROUTE_CADDY_CONVERGE && fails.load(Ordering::SeqCst) {
            return Err(ActionError::coded(
                "route.caddy_invalid",
                "caddy refused the config",
            ));
        }
        answer(kind, params)
    });
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        online_node(&agent, "edge", &["ingress"]).await;
        let create = async |domain: &str, edge_cache: bool| {
            let body = json!({"domain": domain, "publication": "public", "node": "edge",
                "upstream": "https://shop.prod", "edge_cache": edge_cache});
            let (st, res) = call(&s, Method::POST, "/api/v1/routes", Some(body)).await;
            assert_eq!(st, StatusCode::ACCEPTED, "{res}");
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            done["result"]["route"]["id"].as_i64().unwrap()
        };
        let cached = create("shop.example", true).await;
        let plain = create("docs.example", false).await;
        let rotate = async |id: i64| {
            let uri = format!("/api/v1/routes/{id}/cache/token/rotate");
            call(&s, Method::POST, &uri, None).await
        };
        let token = async || {
            let uri = format!("/api/v1/routes/{cached}/cache/token");
            let (st, res) = call(&s, Method::GET, &uri, None).await;
            assert_eq!(st, StatusCode::OK, "{res}");
            res["data"]["token"].as_str().unwrap().to_owned()
        };
        let original = token().await;

        let sent = agent.runs().len();
        let (st, res) = rotate(plain).await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "route.edge_cache_disabled");
        let (st, res) = rotate(999_999).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{res}");
        assert_eq!(
            agent.runs().len(),
            sent,
            "a refused rotation sends no order"
        );

        // The first rotation still waits for its receipt.
        failing.store(true, Ordering::SeqCst);
        agent.hold_kind(action::ROUTE_CADDY_CONVERGE);
        let (st, first) = rotate(cached).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{first}");
        agent.wait_for_held_receipt().await;
        let (st, busy) = rotate(cached).await;
        assert_eq!(st, StatusCode::CONFLICT, "{busy}");
        assert_eq!(busy["error"]["code"], "operation.target_busy");
        s.bus.release_held();
        let failed = finished(&s, first["data"]["id"].as_str().unwrap()).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert_eq!(failed["error_code"], "route.caddy_invalid", "{failed}");
        let refused = purge_token(&agent, cached);
        assert_ne!(refused, original);
        assert!(!failed.to_string().contains(&refused));
        assert_eq!(token().await, original);

        failing.store(false, Ordering::SeqCst);
        let (st, retry) = rotate(cached).await;
        assert_eq!(st, StatusCode::ACCEPTED, "{retry}");
        let done = finished(&s, retry["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let rotated = token().await;
        assert_eq!(rotated, purge_token(&agent, cached));
        assert!(rotated != original && rotated != refused);
    }));
}

/// The purge token of Route `id` in the last Caddy converge.
fn purge_token(agent: &Agent, id: i64) -> String {
    let converge = agent
        .runs()
        .into_iter()
        .rfind(|run| run.kind == action::ROUTE_CADDY_CONVERGE)
        .unwrap();
    let site = converge.params["sites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|site| site["id"] == id)
        .unwrap();
    site["edge_cache"]["purge_token"]
        .as_str()
        .unwrap()
        .to_owned()
}

/// Runs `test` on a Hub with a fake agent.
fn with_hub(test: impl AsyncFnOnce(crate::api::tests::TestState, Arc<Agent>)) {
    let dir = tempfile::tempdir().unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&dir.path().join("hub.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        test(state(&app).await, agent).await;
    }));
}

/// The online node `name`, with this address on WireGuard.
async fn enrolled(agent: &Agent, name: &str, wireguard: Option<&str>) {
    let now = Utc::now();
    let settings = orbit_proto::RoleSettings::default();
    let host = format!("{name}.example.test");
    db::insert_node_with_settings(name, &host, &[], &settings, wireguard, now)
        .await
        .unwrap();
    db::set_nats_key(name, &format!("synthetic-{name}"))
        .await
        .unwrap();
    let seal = agent.seal_key(name);
    db::record_seal_key(name, &seal).await.unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
}

/// `edge`, which serves Routes.
async fn proxy_node(agent: &Agent, wireguard: Option<&str>) {
    enrolled(agent, "edge", wireguard).await;
    db::set_role("edge", "app-prod", "active", Utc::now())
        .await
        .unwrap();
}

/// Gives `name` strict access and an agent that keeps its firewall, which holds what the records give it by now.
async fn make_strict(s: &crate::api::tests::TestState, agent: &Agent, name: &str) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    agent.keep_firewall(name, fake::Node::default());
    fake::announce_strict(s, name).await;
    crate::presence::test_come_online(s, name, Utc::now())
        .await
        .unwrap();
    refresh(s).await;
    assert!(agent.firewall(name, |f| f.held.is_some()));
}

/// A Docker Process of `node` that publishes `port`.
async fn node_process(node: &str, name: &str, port: &str) {
    let spec = json!({"image": "example.test/a:1", "ports": [port]});
    let process = db::processes::NewProcess {
        node: node.into(),
        instance_id: None,
        project_process_id: None,
        name: name.into(),
        runtime: "docker".into(),
        spec: spec.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    db::processes::insert_process(&process, Utc::now())
        .await
        .unwrap();
}

/// An operator's rule that its node takes with the next snapshot.
async fn rule(node: &str, action: &str, port: &str, source: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node,
        action,
        port,
        protocol: "any",
        source,
        label: None,
    };
    let id = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    id
}

/// Sends a Route change and answers its Operation once it ended.
async fn change(s: &crate::api::tests::TestState, method: Method, uri: &str, body: Value) -> Value {
    let (status, res) = call(s, method, uri, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

/// Creates a private Route on `node` to `upstream`.
async fn proxy(
    s: &crate::api::tests::TestState,
    domain: &str,
    node: &str,
    upstream: &str,
) -> Value {
    let body = json!({"domain": domain, "node": node, "upstream": upstream});
    change(s, Method::POST, "/api/v1/routes", body).await
}

/// The Operation failed because a strict node did not open a path, for this reason.
fn refused(done: &Value, why: &str) {
    let code = orbit_hub_core::firewall::paths::NOT_OPEN;
    assert_eq!(done["error_code"], code, "{done}");
    assert!(done["error"].as_str().unwrap().contains(why), "{done}");
}

fn succeeded(done: &Value) {
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// How many orders the Caddy of `edge` got.
fn caddy_orders(agent: &Agent) -> usize {
    let runs = agent.runs();
    let to_edge = runs.iter().filter(|r| r.node == "edge");
    to_edge.filter(|r| r.kind.starts_with("route.")).count()
}

/// The exposures that `node` holds, by name.
fn exposed(agent: &Agent, node: &str) -> Vec<String> {
    let held = agent.firewall(node, |f| f.held.clone()).unwrap();
    held.exposures.into_iter().map(|e| e.name).collect()
}

/// A Route that proxies to a Process on a node with strict access: that node opens the port to the Route's own node before
/// Caddy gets the Route, for a new one and for a new upstream of an existing one.
#[test]
fn a_route_to_a_process_on_a_strict_node_waits_for_its_firewall() {
    use orbit_hub_core::firewall::exposures::refresh;

    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        enrolled(&agent, "services", Some("10.44.0.10")).await;
        node_process("services", "panel", "10.44.0.10:3000:80").await;
        node_process("services", "search", "10.44.0.10:7700:80").await;
        make_strict(&s, &agent, "services").await;
        let fails = |code| agent.firewall("services", |f| f.fails = code);
        let panel = "http://10.44.0.10:3000";

        fails(Some("firewall.apply_failed"));
        refused(
            &proxy(&s, "one.orbit", "edge", panel).await,
            "firewall.apply_failed",
        );
        assert_eq!(caddy_orders(&agent), 0);
        let route = rdb::by_domain("one.orbit").await.unwrap().unwrap();
        assert_eq!(route.status, "failed");
        fails(None);
        refresh(&s).await;
        assert_eq!(exposed(&agent, "services"), [""; 0]);

        // The node takes the revision, but an operator's deny comes before what it opens.
        let deny = rule("services", "deny", "3000", "10.44.0.11").await;
        refused(
            &proxy(&s, "denied.orbit", "edge", panel).await,
            "denies 3000/tcp",
        );
        assert_eq!(caddy_orders(&agent), 0);
        db::firewall::delete(deny).await.unwrap();

        // No Process publishes this port, so nothing opens it. An operator's rule can.
        let unknown = "http://10.44.0.10:9000";
        refused(
            &proxy(&s, "unknown.orbit", "edge", unknown).await,
            "nothing opens 9000/tcp",
        );
        assert_eq!(caddy_orders(&agent), 0);
        assert_eq!(exposed(&agent, "services"), [""; 0]);
        let allow = rule("services", "allow", "9000", "10.44.0.11").await;
        succeeded(&proxy(&s, "known.orbit", "edge", unknown).await);
        db::firewall::delete(allow).await.unwrap();

        succeeded(&proxy(&s, "two.orbit", "edge", panel).await);
        let open = ["process-3000-tcp-wireguard-docker"];
        assert_eq!(exposed(&agent, "services"), open);

        let route = rdb::by_domain("two.orbit").await.unwrap().unwrap();
        let uri = format!("/api/v1/routes/{}", route.id);
        let moved = json!({"upstream": "http://10.44.0.10:7700"});
        let before = caddy_orders(&agent);
        fails(Some("firewall.apply_failed"));
        refused(
            &change(&s, Method::PATCH, &uri, moved.clone()).await,
            "firewall.apply_failed",
        );
        assert_eq!(caddy_orders(&agent), before);
        let kept = rdb::get(route.id).await.unwrap().unwrap();
        assert_eq!(kept.upstream.as_deref(), Some(panel));
        fails(None);
        refresh(&s).await;
        assert_eq!(exposed(&agent, "services"), open);
        succeeded(&change(&s, Method::PATCH, &uri, moved).await);
        // The former port closes once nobody uses it.
        refresh(&s).await;
        let open = ["process-7700-tcp-wireguard-docker"];
        assert_eq!(exposed(&agent, "services"), open);
    });
}

/// What a proxy has on its own node, at any of its addresses, does not pass its firewall.
#[test]
fn a_proxy_to_its_own_strict_node_opens_nothing() {
    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        node_process("edge", "panel", "10.44.0.11:3000:80").await;
        make_strict(&s, &agent, "edge").await;
        let before = agent.runs().len();
        // It could not even take a revision.
        agent.firewall("edge", |f| f.fails = Some("firewall.apply_failed"));
        for (domain, upstream) in [
            ("loopback.orbit", "http://127.0.0.1:3000"),
            ("named.orbit", "http://localhost:3000"),
            ("own.orbit", "http://10.44.0.11:3000"),
            ("host.orbit", "http://10.44.0.11:9000"),
        ] {
            succeeded(&proxy(&s, domain, "edge", upstream).await);
        }
        let runs = agent.runs().split_off(before);
        assert!(runs.iter().all(|r| r.kind != action::FIREWALL_APPLY));
        assert_eq!(db::held_paths::list().await.unwrap(), []);
    });
}

/// A VPN, and with it the private DNS: each node answers as `<node>.fleet.test`.
async fn private_names() {
    let vpn = db::vpn::Settings {
        address: "10.44.0.1/24".into(),
        listen_port: 51820,
        endpoint: None,
        domain: "fleet.test".into(),
        hub_node: None,
        imported_domains: Vec::new(),
        zone_digest: None,
        applied_input: None,
        peer_policy: None,
        converged_at: None,
    };
    db::vpn::set_settings(&vpn, Utc::now()).await.unwrap();
}

/// The private DNS answers the proxy for an upstream that is a name, and that node's firewall counts.
#[test]
fn an_upstream_with_a_private_name_waits_for_its_strict_node() {
    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        enrolled(&agent, "services", Some("10.44.0.10")).await;
        node_process("services", "panel", "10.44.0.10:3000:80").await;
        make_strict(&s, &agent, "services").await;
        private_names().await;
        let named = "http://services.fleet.test:3000";

        let deny = rule("services", "deny", "3000", "any").await;
        refused(
            &proxy(&s, "denied.orbit", "edge", named).await,
            "denies 3000/tcp",
        );
        assert_eq!(caddy_orders(&agent), 0);
        db::firewall::delete(deny).await.unwrap();
        succeeded(&proxy(&s, "named.orbit", "edge", named).await);
        let open = ["process-3000-tcp-wireguard-docker"];
        assert_eq!(exposed(&agent, "services"), open);
        // A name that only another DNS knows is no managed node.
        let outside = "http://services.example.com:9000";
        succeeded(&proxy(&s, "outside.orbit", "edge", outside).await);
    });
}

/// The web ports of a public Route's node are open to everyone, over UDP too, before Caddy serves it. A private Route never
/// opens them.
#[test]
fn only_a_public_route_opens_the_web_ports_and_does_so_first() {
    use orbit_hub_core::firewall::exposures::refresh;

    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        make_strict(&s, &agent, "edge").await;
        let public = |exposures: Vec<String>| {
            let wan = exposures.into_iter().filter(|name| name.ends_with("-wan"));
            wan.collect::<Vec<_>>()
        };
        let web = ["web-443-tcp-wan", "web-443-udp-wan", "web-80-tcp-wan"];
        // What `edge` had open to the internet when its Caddy got order number `nth`.
        let held_at = |nth: usize| {
            let runs = agent.runs();
            let caddy = |(_, r): &(usize, &crate::bus::fake::Run)| r.kind.starts_with("route.");
            let (at, _) = runs.iter().enumerate().filter(caddy).nth(nth).unwrap();
            let mut applied = runs[..at].iter();
            let last = applied.rfind(|r| r.kind == action::FIREWALL_APPLY);
            let exposures = last.map(|r| r.params["snapshot"]["exposures"].clone());
            let exposures = exposures.unwrap_or(json!([]));
            let names = exposures.as_array().unwrap().iter();
            public(names.map(|e| e["name"].as_str().unwrap().into()).collect())
        };
        let upstream = "http://203.0.113.20:8080";
        let private = proxy(&s, "shop.orbit", "edge", upstream).await;
        succeeded(&private);
        refresh(&s).await;
        assert_eq!(held_at(0), [""; 0]);
        assert_eq!(public(exposed(&agent, "edge")), [""; 0]);

        // HTTP/3 alone is closed.
        let deny = db::firewall::NewRule {
            node: "edge",
            action: "deny",
            port: "443",
            protocol: "udp",
            source: "any",
            label: None,
        };
        let deny = db::firewall::insert(&deny, Utc::now()).await.unwrap();
        let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
        let query = db::sql(hold).unwrap().bind(deny);
        query.statement().await.unwrap();
        let body = json!({"domain": "shop.example.test", "node": "edge", "upstream": upstream,
            "publication": "public"});
        let create = async || change(&s, Method::POST, "/api/v1/routes", body.clone()).await;
        refused(&create().await, "denies 443/udp");
        let id = private["result"]["route"]["id"].as_i64().unwrap();
        let uri = format!("/api/v1/routes/{id}");
        let publish = json!({"publication": "public"});
        refused(
            &change(&s, Method::PATCH, &uri, publish.clone()).await,
            "denies 443/udp",
        );
        assert_eq!(caddy_orders(&agent), 1);
        db::firewall::delete(deny).await.unwrap();
        refresh(&s).await;
        assert_eq!(public(exposed(&agent, "edge")), [""; 0]);

        // A private Route that becomes public, and the way back.
        succeeded(&change(&s, Method::PATCH, &uri, publish).await);
        assert_eq!(held_at(1), web);
        let hide = json!({"publication": "private"});
        succeeded(&change(&s, Method::PATCH, &uri, hide).await);
        refresh(&s).await;
        assert_eq!(public(exposed(&agent, "edge")), [""; 0]);

        succeeded(&create().await);
        assert_eq!(held_at(3), web);
        refresh(&s).await;
        assert_eq!(public(exposed(&agent, "edge")), web);
    });
}

/// Two Clusters use one LAN address for a host service that no record names. The Route's own Cluster decides which node's
/// firewall counts, whichever of the two names comes first.
#[test]
fn an_upstream_on_a_shared_lan_address_asks_the_node_of_its_own_cluster() {
    use orbit_hub_core::firewall::exposures::refresh;

    for (ours, theirs) in [("a-backend", "z-backend"), ("z-backend", "a-backend")] {
        with_hub(async |s, agent| {
            let now = Utc::now();
            proxy_node(&agent, Some("10.44.0.11")).await;
            enrolled(&agent, ours, Some("10.44.0.12")).await;
            enrolled(&agent, theirs, Some("10.44.0.13")).await;
            for (name, members) in [
                ("home", vec![("edge", 30), (ours, 40)]),
                ("away", vec![(theirs, 40)]),
            ] {
                let fields = db::clusters::Fields {
                    name: name.into(),
                    tld: Some(name.into()),
                };
                let cluster = db::clusters::insert(&fields, now).await.unwrap();
                for (node, lan) in members {
                    db::node_settings::set_lan_ip(node, Some([192, 168, 6, lan].into()))
                        .await
                        .unwrap();
                    db::clusters::add_member(cluster, node, now).await.unwrap();
                }
            }
            for name in [ours, theirs] {
                make_strict(&s, &agent, name).await;
            }
            refresh(&s).await;
            let upstream = "http://192.168.6.40:9000";
            let allow = rule(ours, "allow", "9000", "192.168.6.30").await;
            succeeded(&proxy(&s, "one.orbit", "edge", upstream).await);

            db::firewall::delete(allow).await.unwrap();
            rule(ours, "deny", "9000", "192.168.6.30").await;
            rule(theirs, "allow", "9000", "192.168.6.30").await;
            let before = caddy_orders(&agent);
            refused(
                &proxy(&s, "two.orbit", "edge", upstream).await,
                "denies 9000/tcp",
            );
            assert_eq!(caddy_orders(&agent), before);
        });
    }
}

/// The proxy is in no Cluster and has no LAN address on record, so nothing shows that it reaches the backend's LAN. The only
/// Process at that address is on a strict node all the same, and that one lets it in only when it can tell who comes.
#[test]
fn a_proxy_without_a_lan_address_never_skips_the_strict_node_of_its_upstream() {
    use orbit_hub_core::firewall::exposures::refresh;

    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        enrolled(&agent, "backend", Some("10.44.0.12")).await;
        let lan = async |name: &str, last: u8| {
            let address = Some([192, 168, 6, last].into());
            db::node_settings::set_lan_ip(name, address).await.unwrap();
        };
        lan("backend", 40).await;
        node_process("backend", "panel", "192.168.6.40:3000:80").await;
        make_strict(&s, &agent, "backend").await;
        refresh(&s).await;
        let deny = rule("backend", "deny", "3000", "any").await;
        let upstream = "http://192.168.6.40:3000";
        refused(
            &proxy(&s, "denied.orbit", "edge", upstream).await,
            "node edge has no address",
        );
        db::firewall::delete(deny).await.unwrap();
        refused(
            &proxy(&s, "nameless.orbit", "edge", upstream).await,
            "node edge has no address",
        );
        assert_eq!(caddy_orders(&agent), 0);
        // With an address on that LAN the backend can admit it.
        lan("edge", 30).await;
        succeeded(&proxy(&s, "known.orbit", "edge", upstream).await);
    });
}

/// The private DNS answers a Cluster's Router its own address for `shop-alt.prod`, but its Caddy dials the member that serves the
/// name, on that member's own HTTPS port. The member's firewall counts, not the Router's.
#[test]
fn a_production_name_on_its_router_waits_for_the_strict_member_behind_it() {
    use orbit_hub_core::vpn_zone::ClusterAnswer;

    with_hub(async |s, agent| {
        let now = Utc::now();
        proxy_node(&agent, Some("10.44.0.11")).await;
        enrolled(&agent, "shops", Some("10.44.0.12")).await;
        db::set_role("shops", "app-prod", "active", now)
            .await
            .unwrap();
        let settings = orbit_proto::RoleSettings {
            caddy_https_port: Some(8443),
            ..Default::default()
        };
        db::node_settings::set_settings("shops", &settings)
            .await
            .unwrap();
        let fields = db::clusters::Fields {
            name: "production".into(),
            tld: None,
        };
        let cluster = db::clusters::insert(&fields, now).await.unwrap();
        for (node, last) in [("edge", 30), ("shops", 40)] {
            db::node_settings::set_lan_ip(node, Some([192, 168, 6, last].into()))
                .await
                .unwrap();
            db::clusters::add_member(cluster, node, now).await.unwrap();
        }
        let active = db::clusters::State::Active;
        db::clusters::set_router(cluster, Some("edge"), Some("active"), None, active, now)
            .await
            .unwrap();
        let served = db::routes::NewRoute {
            domain: "shop-alt.prod".into(),
            node: "shops".into(),
            publication: "private".into(),
            upstream: Some("http://127.0.0.1:9000".into()),
            instance_id: None,
            web_root: None,
        };
        let served = rdb::insert(&served, now).await.unwrap().unwrap();
        rdb::set_status(served, "active", now).await.unwrap();
        private_names().await;
        let router = ClusterAnswer {
            cluster_id: cluster,
            tld: None,
            names: vec!["shop-alt.prod".into()],
            router_address: [10, 44, 0, 11].into(),
        };
        db::vpn::set_cluster_answer(&router, now).await.unwrap();
        make_strict(&s, &agent, "shops").await;

        let shop = "https://shop-alt.prod";
        let create = async |domain: &str, upstream: &str| {
            let body = json!({"domain": domain, "node": "edge", "publication": "public",
                "upstream": upstream});
            change(&s, Method::POST, "/api/v1/routes", body).await
        };
        let done = create("live.example.test", "http://203.0.113.20:8080").await;
        succeeded(&done);
        let live = done["result"]["route"]["id"].as_i64().unwrap();
        let uri = format!("/api/v1/routes/{live}");
        let switch = async || {
            let body = json!({"upstream": shop});
            change(&s, Method::PATCH, &uri, body).await
        };
        let before = caddy_orders(&agent);
        let kept = async || {
            assert_eq!(caddy_orders(&agent), before);
            let route = rdb::get(live).await.unwrap().unwrap();
            assert_eq!(route.upstream.as_deref(), Some("http://203.0.113.20:8080"));
        };

        // The member is away and has said nothing to this Hub.
        s.presence.forget("shops");
        refused(&create("away.example.test", shop).await, "node.offline");
        refused(&switch().await, "node.offline");
        kept().await;
        crate::presence::test_come_online(&s, "shops", now)
            .await
            .unwrap();

        // Its own port counts, not the one in the name's URL.
        let deny = rule("shops", "deny", "8443", "192.168.6.30").await;
        refused(
            &create("denied.example.test", shop).await,
            "denies 8443/tcp",
        );
        refused(&switch().await, "denies 8443/tcp");
        kept().await;
        // What the Router serves itself is a local dial, over HTTP under the same name too.
        succeeded(&proxy(&s, "own.orbit", "edge", "https://10.44.0.11").await);
        succeeded(&proxy(&s, "plain.orbit", "edge", "http://shop-alt.prod").await);
        // The part of the Hub under test has no Cluster changes, which end this once the Router followed the two private Routes.
        db::clusters::router_settled(cluster, "edge").await.unwrap();
        db::firewall::delete(deny).await.unwrap();

        // A cleared LAN address that the Router did not take yet: its Caddy still dials over the LAN, whatever its record says.
        let lan = |last: Option<u8>| last.map(|last| [192, 168, 6, last].into());
        db::node_settings::set_lan_ip("edge", lan(None))
            .await
            .unwrap();
        let former = Some("192.168.6.30");
        db::clusters::record_router_lan_change(cluster, "edge", former, None, now)
            .await
            .unwrap();
        let why = "changing the address of node edge";
        refused(&create("changing.example.test", shop).await, why);
        refused(&switch().await, why);
        assert_eq!(caddy_orders(&agent), before + 2);
        let route = rdb::get(live).await.unwrap().unwrap();
        assert_eq!(route.upstream.as_deref(), Some("http://203.0.113.20:8080"));
        db::node_settings::set_lan_ip("edge", lan(Some(30)))
            .await
            .unwrap();
        db::clusters::finish_router_lan_change(cluster)
            .await
            .unwrap();

        rule("shops", "deny", "443", "192.168.6.30").await;
        succeeded(&switch().await);
        succeeded(&create("shop.example.test", shop).await);
        assert!(exposed(&agent, "shops").contains(&"web-8443-tcp-lan".to_owned()));
        assert_eq!(db::held_paths::list().await.unwrap(), []);
    });
}

/// A new cache token changes the public site, so its Route needs its way as for any other change.
#[test]
fn a_token_rotation_waits_for_the_firewall_and_keeps_the_token() {
    with_hub(async |s, agent| {
        enrolled(&agent, "edge", Some("10.44.0.11")).await;
        db::set_role("edge", "ingress", "active", Utc::now())
            .await
            .unwrap();
        enrolled(&agent, "services", Some("10.44.0.10")).await;
        node_process("services", "panel", "10.44.0.10:3000:80").await;
        make_strict(&s, &agent, "services").await;
        make_strict(&s, &agent, "edge").await;
        let body = json!({"domain": "shop.example.test", "node": "edge", "publication": "public",
            "upstream": "http://10.44.0.10:3000", "edge_cache": true});
        let done = change(&s, Method::POST, "/api/v1/routes", body).await;
        succeeded(&done);
        let id = done["result"]["route"]["id"].as_i64().unwrap();
        let uri = format!("/api/v1/routes/{id}/cache/token");
        let token = async || {
            let (status, res) = call(&s, Method::GET, &uri, None).await;
            assert_eq!(status, StatusCode::OK);
            res["data"]["token"].as_str().unwrap().to_owned()
        };
        let rotate = async || {
            let (status, res) = call(&s, Method::POST, &format!("{uri}/rotate"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            finished(&s, res["data"]["id"].as_str().unwrap()).await
        };
        let original = token().await;
        let before = caddy_orders(&agent);
        for (node, port, why) in [
            ("services", "3000", "denies 3000/tcp"),
            ("edge", "443", "denies 443/"),
        ] {
            let deny = rule(node, "deny", port, "any").await;
            refused(&rotate().await, why);
            assert_eq!(caddy_orders(&agent), before);
            assert!(token().await == original);
            db::firewall::delete(deny).await.unwrap();
        }
        succeeded(&rotate().await);
        assert_eq!(caddy_orders(&agent), before + 1);
        assert!(token().await != original);
    });
}

/// An operator closes HTTP/3 alone on `node`.
async fn deny_http3(node: &str) -> i64 {
    let deny = rule(node, "deny", "443", "any").await;
    db::sql("UPDATE firewall_rules SET protocol = 'udp' WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    deny
}

/// A public Route switches to another Instance only while its strict node lets everyone in. Refused, the previous target serves on
/// and neither Instance changes.
#[test]
fn a_target_switch_waits_for_the_web_ports_and_keeps_the_target() {
    with_hub(async |s, agent| {
        let (first, id) = dev_instance_with_route(&agent).await;
        let project = idb::get(first).await.unwrap().unwrap().project_id;
        let failed = idb::status::FAILED;
        idb::set_status(first, failed, Utc::now()).await.unwrap();
        let second = second_dev_instance(project, "replacement", "10.253.0.21").await;
        let public = json!({"domain": "shop.example.test", "publication": "public"});
        let uri = format!("/api/v1/routes/{id}");
        succeeded(&change(&s, Method::PATCH, &uri, public).await);
        let address = "10.44.0.11".parse().unwrap();
        db::vpn::set_wireguard_ip("prod", Some(address))
            .await
            .unwrap();
        db::set_nats_key("prod", "synthetic-prod").await.unwrap();
        let seal = agent.seal_key("prod");
        db::record_seal_key("prod", &seal).await.unwrap();
        crate::presence::test_seen("prod", "0.1.0", Utc::now())
            .await
            .unwrap();
        make_strict(&s, &agent, "prod").await;

        let uri = format!("{uri}/target");
        let switch = async || {
            let body = json!({"instance_id": second});
            change(&s, Method::PUT, &uri, body).await
        };
        let sent = |since: usize| {
            let runs = agent.runs().split_off(since).into_iter();
            let kinds = runs.map(|r| r.kind).filter(|k| !k.starts_with("firewall."));
            kinds.collect::<Vec<_>>()
        };
        let deny = deny_http3("prod").await;
        let since = agent.runs().len();
        refused(&switch().await, "denies 443/udp");
        assert_eq!(sent(since), [""; 0]);
        let route = rdb::get(id).await.unwrap().unwrap();
        assert_eq!(route.instance_id, Some(first));
        assert_eq!(idb::get(second).await.unwrap().unwrap().domain, None);
        assert_eq!(db::held_paths::list().await.unwrap(), []);

        db::firewall::delete(deny).await.unwrap();
        succeeded(&switch().await);
        assert_eq!(sent(since)[0], action::ROUTE_CADDY_CONVERGE);
        let route = rdb::get(id).await.unwrap().unwrap();
        assert_eq!(route.instance_id, Some(second));
    });
}

/// Every Route that one send makes live is admitted before the first of them goes out.
#[test]
fn one_refused_route_holds_back_the_whole_set() {
    with_hub(async |s, agent| {
        proxy_node(&agent, Some("10.44.0.11")).await;
        enrolled(&agent, "services", Some("10.44.0.10")).await;
        node_process("services", "panel", "10.44.0.10:3000:80").await;
        make_strict(&s, &agent, "services").await;
        let mut pending = Vec::new();
        for (domain, port) in [("open.orbit", 3000), ("closed.orbit", 9000)] {
            let new = rdb::NewRoute {
                domain: domain.into(),
                publication: "private".into(),
                node: "edge".into(),
                instance_id: None,
                web_root: None,
                upstream: Some(format!("http://10.44.0.10:{port}")),
            };
            let id = rdb::insert(&new, Utc::now()).await.unwrap().unwrap();
            pending.push(rdb::get(id).await.unwrap().unwrap());
        }
        let publish = async || {
            let op = crate::operations::record("edge", "proof.publish", json!({})).await;
            let (op, routes) = (op.unwrap(), pending.clone());
            let id = op.id.to_string();
            crate::operations::run(&s, op, |s| async move {
                crate::api::routes::publish_step(&s, "edge", &routes, "publish").await
            });
            finished(&s, &id).await
        };
        refused(&publish().await, "nothing opens 9000/tcp");
        assert_eq!(caddy_orders(&agent), 0);
        rule("services", "allow", "9000", "10.44.0.11").await;
        succeeded(&publish().await);
        assert_eq!(caddy_orders(&agent), 1);
        let last = agent.runs().pop().unwrap();
        assert_eq!(last.params["sites"].as_array().unwrap().len(), 2);
    });
}

const PANEL: &str = "http://10.44.0.10:3000";
const SEARCH: &str = "http://10.44.0.10:7700";

/// `live.orbit` on `edge` proxies to [`PANEL`] on the strict node `services`, which publishes [`SEARCH`] too. Answers the Route.
async fn live_proxy(s: &crate::api::tests::TestState, agent: &Agent) -> i64 {
    proxy_node(agent, Some("10.44.0.11")).await;
    enrolled(agent, "services", Some("10.44.0.10")).await;
    node_process("services", "panel", "10.44.0.10:3000:80").await;
    node_process("services", "search", "10.44.0.10:7700:80").await;
    make_strict(s, agent, "services").await;
    succeeded(&proxy(s, "live.orbit", "edge", PANEL).await);
    rdb::by_domain("live.orbit").await.unwrap().unwrap().id
}

/// The site of [`live_proxy`] is as it was: its record, its way, and no other.
async fn untouched(s: &crate::api::tests::TestState, agent: &Agent, id: i64) {
    let route = rdb::get(id).await.unwrap().unwrap();
    assert_eq!(
        (route.upstream.as_deref(), &*route.status),
        (Some(PANEL), "active")
    );
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    orbit_hub_core::firewall::exposures::refresh(s).await;
    let open = ["process-3000-tcp-wireguard-docker"];
    assert_eq!(exposed(agent, "services"), open);
}

/// Waits until a Route change holds its new way.
async fn wait_for_path() {
    for _ in 0..1000 {
        if !db::held_paths::list().await.unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the change asked for no path");
}

/// A cancel while the strict node has yet to confirm: Caddy gets nothing, and the way it waited for closes.
#[test]
fn a_cancelled_wait_leaves_the_site_and_its_way() {
    use crate::locks::{Key, ResourceKind};

    with_hub(async |s, agent| {
        let id = live_proxy(&s, &agent).await;
        let before = caddy_orders(&agent);
        let key = Key::new(ResourceKind::FirewallSend, "services");
        let busy = s.locks.claim([key], None).await.unwrap();
        let uri = format!("/api/v1/routes/{id}");
        let body = json!({"upstream": SEARCH});
        let (status, res) = call(&s, Method::PATCH, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        let op = res["data"]["id"].as_str().unwrap();
        wait_for_path().await;
        assert!(s.operation_runs.request(op.parse().unwrap()));
        let done = finished(&s, op).await;
        assert_eq!(done["status"], "cancelled", "{done}");
        drop(busy);
        assert_eq!(caddy_orders(&agent), before);
        untouched(&s, &agent, id).await;
    });
}

/// A Hub restart ends the change of an upstream while it waits for the strict node, or after Caddy took it (`sent`). The new way
/// closes with it, so Caddy has to dial the recorded one, which stayed open.
fn restart_during_a_change(sent: bool) {
    use crate::locks::{Key, ResourceKind};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let id = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        let id = live_proxy(&s, &agent).await;
        let lock = Key::new(ResourceKind::FirewallSend, "services");
        let busy = if sent {
            agent.hold_kind(action::ROUTE_CADDY_SWITCH);
            None
        } else {
            Some(s.locks.claim([lock], None).await.unwrap())
        };
        let uri = format!("/api/v1/routes/{id}");
        let body = json!({"upstream": SEARCH});
        let (status, res) = call(&s, Method::PATCH, &uri, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        if sent {
            agent.wait_for_held_receipt().await;
        } else {
            wait_for_path().await;
        }
        std::mem::forget(busy);
        id
    }));
    drop(first);
    agent.hold(false);
    let before = agent.runs().len();

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        use orbit_hub_core::firewall::fake;

        let s = state(&second).await;
        for node in ["edge", "services"] {
            let now = Utc::now();
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        fake::announce_strict(&s, "services").await;
        let unsettled = crate::api::routes::unsettled_nodes().await.unwrap();
        assert_eq!(unsettled, BTreeSet::from(["edge".to_owned()]));
        crate::operations::resume(&s, |_, op| panic!("unexpected durable job {}", op.kind))
            .await
            .unwrap();
        crate::api::routes::restore_recorded(&s, unsettled).await;
        let restored = "SELECT id FROM operations WHERE kind = 'route.caddy_converge'";
        let restored: Option<String> = db::sql(restored).unwrap().scalar().await.unwrap();
        succeeded(&finished(&s, &restored.unwrap()).await);
        untouched(&s, &agent, id).await;
        let runs = agent.runs().split_off(before);
        let last = runs.iter().rfind(|r| r.kind.starts_with("route.")).unwrap();
        assert_eq!(last.kind, action::ROUTE_CADDY_CONVERGE);
        assert_eq!(last.params["sites"][0]["upstream"], PANEL);
        assert_eq!(last.params["keep"], json!([]));
    }));
}

#[test]
fn a_restart_during_the_wait_leaves_the_site_and_its_way() {
    restart_during_a_change(false);
}

#[test]
fn a_restart_after_caddy_took_the_change_restores_the_site() {
    restart_during_a_change(true);
}

/// A Route proxies to the inbox of a node that has `mail-dev` alone. A switch of that node waits behind another sender and is put back.
/// The legacy table that stays opens the web ports of `mail-dev` over WireGuard and not to its LAN, so Caddy gets no site that would
/// lead nowhere.
#[test]
fn a_proxy_to_a_mail_node_goes_by_the_table_that_a_failed_switch_leaves() {
    use crate::locks::{Key, ResourceKind};
    use orbit_hub_core::firewall::{fake, snapshot};
    use orbit_proto::firewall::exposure::Access;

    with_hub(async |s, agent| {
        enrolled(&agent, "edge", Some("10.44.0.11")).await;
        enrolled(&agent, "mail", Some("10.44.0.10")).await;
        for (name, role, last) in [("edge", "ingress", 11), ("mail", "mail-dev", 10)] {
            db::set_role(name, role, "active", Utc::now())
                .await
                .unwrap();
            let lan = Some([192, 168, 6, last].into());
            db::node_settings::set_lan_ip(name, lan).await.unwrap();
        }
        let node = fake::Node {
            tells_access: true,
            reverts: Some(("firewall.unconfirmed", "no answer")),
            ..fake::Node::default()
        };
        agent.keep_firewall("mail", node);
        fake::announce_access(&s, "mail");
        crate::presence::test_come_online(&s, "mail", Utc::now())
            .await
            .unwrap();
        let publishes = async |domain: &str, upstream: &str| {
            snapshot::deliver(&s, "mail").await.unwrap();
            let report = fake::report(&s, "mail");
            crate::presence::test_report(&s, report, Utc::now())
                .await
                .unwrap();
            let key = Key::new(ResourceKind::FirewallSend, "mail");
            let busy = s.locks.claim([key], None).await.unwrap();
            let switch = snapshot::switch::request(&s, "mail", Access::Strict).await;
            let switch = switch.unwrap().unwrap();
            let before = caddy_orders(&agent);
            let body = json!({"domain": domain, "node": "edge", "upstream": upstream});
            let (status, res) = call(&s, Method::POST, "/api/v1/routes", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(caddy_orders(&agent), before, "the switch is still queued");
            drop(busy);
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            let switch = db::get_operation(switch.id).await.unwrap().unwrap();
            assert_eq!(switch.error_code.as_deref(), Some("firewall.unconfirmed"));
            (done, caddy_orders(&agent) - before)
        };
        let lan = "http://192.168.6.10:80";
        let (done, sites) = publishes("inbox.orbit", lan).await;
        refused(&done, "nothing opens 80/tcp");
        assert_eq!(sites, 0, "Caddy got the site");

        let (done, sites) = publishes("tunnel.orbit", "http://10.44.0.10:80").await;
        succeeded(&done);
        assert!(sites > 0);
        rule("mail", "allow", "80", "192.168.6.11").await;
        let (done, _) = publishes("allowed.orbit", lan).await;
        succeeded(&done);
    });
}

/// The backend has its private address as the host it was enrolled with, another one on WireGuard, and no `lan_ip`. No record says how a
/// proxy reaches it there, so nobody knows as whom. A deny for everyone meets the proxy all the same, once a switch comes to nothing.
#[test]
fn a_proxy_to_an_enrollment_host_goes_by_the_denies_that_a_failed_switch_leaves() {
    use crate::locks::{Key, ResourceKind};
    use orbit_hub_core::firewall::{fake, snapshot};
    use orbit_proto::firewall::exposure::Access;

    with_hub(async |s, agent| {
        enrolled(&agent, "edge", Some("10.44.0.11")).await;
        db::set_role("edge", "ingress", "active", Utc::now())
            .await
            .unwrap();
        enrolled(&agent, "backend", Some("10.44.0.10")).await;
        db::sql("UPDATE nodes SET host = '192.168.6.10' WHERE name = 'backend'")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let node = fake::Node {
            tells_access: true,
            reverts: Some(("firewall.unconfirmed", "no answer")),
            ..fake::Node::default()
        };
        agent.keep_firewall("backend", node);
        fake::announce_access(&s, "backend");
        crate::presence::test_come_online(&s, "backend", Utc::now())
            .await
            .unwrap();
        let publishes = async |domain: &str, upstream: &str| {
            snapshot::deliver(&s, "backend").await.unwrap();
            let report = fake::report(&s, "backend");
            crate::presence::test_report(&s, report, Utc::now())
                .await
                .unwrap();
            let key = Key::new(ResourceKind::FirewallSend, "backend");
            let busy = s.locks.claim([key], None).await.unwrap();
            let switch = snapshot::switch::request(&s, "backend", Access::Strict).await;
            let switch = switch.unwrap().unwrap();
            let before = caddy_orders(&agent);
            let body = json!({"domain": domain, "node": "edge", "upstream": upstream});
            let (status, res) = call(&s, Method::POST, "/api/v1/routes", Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert_eq!(caddy_orders(&agent), before, "the switch is still queued");
            drop(busy);
            let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
            let switch = db::get_operation(switch.id).await.unwrap().unwrap();
            assert_eq!(switch.error_code.as_deref(), Some("firewall.unconfirmed"));
            (done, caddy_orders(&agent) - before)
        };
        snapshot::deliver(&s, "backend").await.unwrap();
        let host = "http://192.168.6.10:9000";
        let everyone = rule("backend", "deny", "9000", "any").await;
        let (done, sites) = publishes("denied.orbit", host).await;
        refused(&done, "denies 9000/tcp");
        assert_eq!(sites, 0, "Caddy got the site");
        db::firewall::delete(everyone).await.unwrap();
        // One for some of them can be about the proxy too.
        let some = rule("backend", "deny", "9000", "192.168.6.0/24").await;
        let (done, sites) = publishes("some.orbit", host).await;
        refused(&done, "denies 9000/tcp");
        assert_eq!(sites, 0);
        // The way over WireGuard is known, and the deny is not about it.
        let (done, sites) = publishes("tunnel.orbit", "http://10.44.0.10:9000").await;
        succeeded(&done);
        assert!(sites > 0);
        db::firewall::delete(some).await.unwrap();

        // Without a rule the table keeps the port closed there as well. An allow for everyone opens it.
        let (done, sites) = publishes("closed.orbit", host).await;
        refused(&done, "nothing opens 9000/tcp");
        assert_eq!(sites, 0);
        rule("backend", "allow", "9000", "any").await;
        let (done, _) = publishes("allowed.orbit", host).await;
        succeeded(&done);
    });
}
