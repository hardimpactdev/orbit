//! Fixtures for route handlers and their interactions with Instances.
use chrono::Utc;
use orbit_gateway_core::{
    bus::fake::Agent,
    db::{self, instances as idb, routes as rdb},
};
use orbit_proto::action;
use serde_json::{Value, json};
pub fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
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

/// An active, awake development Instance on node `prod` whose own Route serves `shop.orbit`.
pub async fn dev_instance_with_route(agent: &Agent) -> (i64, i64) {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now)
        .await
        .expect("valid Gateway test fixture");
    db::set_role("prod", "app-dev", "active", now)
        .await
        .expect("valid Gateway test fixture");
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .expect("valid Gateway test fixture");
    orbit_gateway_core::presence::test_seen("prod", "0.1.0", now)
        .await
        .expect("valid Gateway test fixture");
    let i = crate::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now)
        .await
        .expect("valid Gateway test fixture");
    idb::rename(i, None, Some("shop.orbit"), now)
        .await
        .expect("valid Gateway test fixture");
    idb::put_environment(i, "APP_URL", &json!("https://shop.orbit"))
        .await
        .expect("valid Gateway test fixture");
    (i, route("shop.orbit", Some(i), "active").await)
}

pub async fn dev_instance_without_route(agent: &Agent) -> i64 {
    let now = Utc::now();
    db::insert_node("prod", "10.0.0.7", &[], now)
        .await
        .expect("valid Gateway test fixture");
    db::set_role("prod", "app-dev", "active", now)
        .await
        .expect("valid Gateway test fixture");
    db::record_seal_key("prod", &agent.seal_key("prod"))
        .await
        .expect("valid Gateway test fixture");
    orbit_gateway_core::presence::test_seen("prod", "0.1.0", now)
        .await
        .expect("valid Gateway test fixture");
    let i = crate::instance_on("prod", "shop", "laravel-app", "active").await;
    idb::set_power(i, idb::power::AWAKE, now)
        .await
        .expect("valid Gateway test fixture");
    i
}

pub async fn route(domain: &str, instance_id: Option<i64>, status: &str) -> i64 {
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
    .expect("valid Gateway test fixture")
    .expect("valid Gateway test fixture");
    rdb::set_status(id, status, Utc::now())
        .await
        .expect("valid Gateway test fixture");
    id
}

pub async fn second_dev_instance(project_id: i64, name: &str, address: &str) -> i64 {
    let now = Utc::now();
    let second = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "prod".into(),
            worker_node: None,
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
    .expect("valid Gateway test fixture");
    idb::set_container(second.id, "instance-2", address, name, "abc1234", now)
        .await
        .expect("valid Gateway test fixture");
    idb::set_status(second.id, idb::status::ACTIVE, now)
        .await
        .expect("valid Gateway test fixture");
    idb::set_power(second.id, idb::power::AWAKE, now)
        .await
        .expect("valid Gateway test fixture");
    second.id
}
