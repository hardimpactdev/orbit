//! Route publication against an agent that answers every order: which Routes a node's converge sends.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, instances as idb, routes as rdb};

fn answer(_: &str, _: &Value) -> Result<Value, String> {
    Ok(json!({}))
}

async fn route(domain: &str, instance_id: Option<i64>, status: &str) -> i64 {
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

/// While instance:clone runs, its production Instance is `creating` and its Route `pending`, and the node has no
/// `upstream.caddy` for it yet. Every other converge on the node leaves that Route out and serves the rest.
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
        db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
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

fn failing_env_write(kind: &str, _: &Value) -> Result<Value, String> {
    if kind == action::INSTANCE_SYNC_ENVIRONMENT {
        return Err("instance.environment_write_failed: disk full".into());
    }
    Ok(json!({}))
}

/// An active, awake development Instance on node `prod` whose own Route serves `shop.orbit`.
async fn dev_instance_with_route(agent: &Agent) -> (i64, i64) {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
    db::set_role("prod", "app-dev", "active", now)
        .await
        .unwrap();
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .unwrap();
    db::record_heartbeat("prod", "0.1.0", now).await.unwrap();
    let i =
        crate::api::instances::tests::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power_state(i, idb::power::AWAKE, now, idb::WakeActivity::Count)
        .await
        .unwrap();
    idb::rename(i, None, Some("shop.orbit"), now).await.unwrap();
    idb::put_environment(i, "APP_URL", &json!("https://shop.orbit"))
        .await
        .unwrap();
    (i, route("shop.orbit", Some(i), "active").await)
}

fn app_url(i: &idb::Instance) -> &Value {
    &i.environment["APP_URL"]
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
                action::INSTANCE_SYNC_ENVIRONMENT
            ]
        );
        let sync = &agent.runs()[1];
        assert_eq!(
            sync.params["set"],
            json!([{"key": "APP_URL", "value": "https://store.orbit"}])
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
        assert_eq!(agent.runs().len(), 3);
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
                action::ROUTE_CADDY_CONVERGE
            ]
        );
    }));
}
