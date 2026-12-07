//! Cluster handler tests. NATS is not running, so every job that reaches an agent fails as for an offline node; the
//! agent paths are proven end to end on a fan-out clone's inner fleet.

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, clusters as cdb};
use crate::{ca, operations};

async fn node(name: &str, lan: Option<&str>, wireguard: Option<&str>) {
    db::insert_node(name, "10.0.0.5", &["app-dev".to_owned()], Utc::now())
        .await
        .unwrap();
    db::set_role(name, "app-dev", "active", Utc::now())
        .await
        .unwrap();
    cdb::set_lan_ip(name, lan).await.unwrap();
    cdb::set_wireguard_ip(name, wireguard).await.unwrap();
}

async fn post(s: &TestState, uri: &str, body: Value) -> (StatusCode, Value) {
    call(s, Method::POST, uri, Some(body)).await
}

async fn create(s: &TestState, body: Value) -> (StatusCode, Value) {
    post(s, "/api/v1/clusters", body).await
}

async fn store_root() {
    let (certificate, key) = ca::testing::root();
    ca::store(&certificate, &key, false).await.unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn create_validates_and_records_an_inactive_cluster(app: Application) {
    let s = state(&app).await;
    for body in [
        json!({}),
        json!({"name": ""}),
        json!({"name": "x".repeat(256)}),
        json!({"name": "lab", "tld": "a.b"}),
        json!({"name": "lab", "tld": "-x"}),
        json!({"name": "lab", "tld": "orbit"}),
        json!({"name": "lab", "tld": 3}),
        json!({"name": "lab", "old_orbit_upstream": "192.168.6.20:443"}),
        json!({"name": "lab", "tld": "test", "old_orbit_upstream": "http://x"}),
        json!({"name": "lab", "state": "active"}),
    ] {
        let (status, res) = create(&s, body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {res}");
        assert_eq!(res["error"]["code"], "validation_failed");
    }
    let (status, res) = create(
        &s,
        json!({"name": "lab", "tld": " TEST ", "old_orbit_upstream": "192.168.6.20:443"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    let c = &res["data"];
    assert_eq!(c["tld"], "test");
    assert_eq!(c["state"], "inactive");
    assert_eq!(c["nodes"], json!([]));
    assert_eq!(c["router"], Value::Null);
    assert_eq!(
        c["old_orbit"],
        json!({"domain": "*.old.test", "upstream": "192.168.6.20:443"})
    );
    // Names and TLDs are unique; an empty TLD is none.
    for body in [
        json!({"name": "lab"}),
        json!({"name": "edge", "tld": "test"}),
    ] {
        let (status, res) = create(&s, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains("already been taken")
        );
    }
    let (status, res) = create(&s, json!({"name": "edge", "tld": ""})).await;
    assert_eq!(status, StatusCode::CREATED, "{res}");
    assert_eq!(res["data"]["tld"], Value::Null);

    let (_, list) = call(&s, Method::GET, "/api/v1/clusters", None).await;
    let names: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["edge", "lab"]);
    let id = c["id"].as_i64().unwrap();
    let (status, _) = call(&s, Method::GET, &format!("/api/v1/clusters/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    for missing in ["999", "x", "0"] {
        let (status, _) = call(
            &s,
            Method::GET,
            &format!("/api/v1/clusters/{missing}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn an_inactive_cluster_records_changes_at_once(app: Application) {
    let s = state(&app).await;
    node("a", Some("192.168.6.30"), Some("10.6.0.8")).await;
    node("b", Some("192.168.6.30"), Some("10.6.0.9")).await;
    let (_, res) = create(&s, json!({"name": "lab", "tld": "test"})).await;
    let id = res["data"]["id"].as_i64().unwrap();
    let uri = |rest: &str| format!("/api/v1/clusters/{id}{rest}");

    let (status, res) = call(&s, Method::PATCH, &uri(""), Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(res["error"]["code"], "cluster.update_required");
    let (status, res) = call(&s, Method::PATCH, &uri(""), Some(json!({"name": "lab"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["meta"]["skipped"], "cluster.update_unchanged");
    let (status, res) = call(
        &s,
        Method::PATCH,
        &uri(""),
        Some(json!({"name": "edge", "tld": "dev"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(
        (res["data"]["name"].as_str(), res["data"]["tld"].as_str()),
        (Some("edge"), Some("dev"))
    );

    let (status, res) = call(&s, Method::PUT, &uri("/nodes/a"), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["nodes"], json!(["a"]));
    // b has a's LAN address: one network, one holder.
    let (status, res) = call(&s, Method::PUT, &uri("/nodes/b"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.lan_ip_conflict");
    // A node belongs to one Cluster.
    let (_, other) = create(&s, json!({"name": "other"})).await;
    let other = other["data"]["id"].as_i64().unwrap();
    let (status, res) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/clusters/{other}/nodes/a"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.membership_conflict");
    let (status, _) = call(&s, Method::PUT, &uri("/nodes/nope"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Destroying needs an empty Cluster; detaching needs force and a member.
    let (status, res) = call(&s, Method::DELETE, &uri(""), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.not_empty");
    let (status, res) = call(&s, Method::DELETE, &uri("/nodes/a"), None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    let (status, res) = call(
        &s,
        Method::DELETE,
        &uri("/nodes/b"),
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.membership_missing");
    let (status, res) = call(
        &s,
        Method::DELETE,
        &uri("/nodes/a"),
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["nodes"], json!([]));
    let (status, res) = call(&s, Method::DELETE, &uri(""), None).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert!(cdb::get(id).await.unwrap().is_none());
}

#[laravel::test(app = crate::app::testing)]
async fn activation_needs_a_router_for_a_tld(app: Application) {
    let s = state(&app).await;
    let (_, res) = create(&s, json!({"name": "lab", "tld": "test"})).await;
    let id = res["data"]["id"].as_i64().unwrap();
    let (status, res) = post(&s, &format!("/api/v1/clusters/{id}/activate"), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.router_required");
    let (status, res) = post(&s, &format!("/api/v1/clusters/{id}/deactivate"), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["meta"]["skipped"], "cluster.state_unchanged");

    // Without a TLD and without Routes to move, activation is recorded at once.
    let (_, res) = create(&s, json!({"name": "plain"})).await;
    let plain = res["data"]["id"].as_i64().unwrap();
    let (status, res) = post(&s, &format!("/api/v1/clusters/{plain}/activate"), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["state"], "active");
    // An active Cluster with a TLD needs a Router; the TLD stays unset.
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/clusters/{plain}"),
        Some(json!({"tld": "test2"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "cluster.router_required");
    let (status, res) = post(
        &s,
        &format!("/api/v1/clusters/{plain}/deactivate"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["state"], "inactive");
}

#[laravel::test(app = crate::app::testing)]
async fn router_set_checks_the_candidate_and_the_ca(app: Application) {
    let s = state(&app).await;
    node("r", Some("192.168.6.20"), Some("10.6.0.7")).await;
    node("nowg", None, None).await;
    node("outside", None, Some("10.6.0.11")).await;
    let (_, res) = create(&s, json!({"name": "lab", "tld": "test"})).await;
    let id = res["data"]["id"].as_i64().unwrap();
    cdb::add_member(id, "r", Utc::now()).await.unwrap();
    cdb::add_member(id, "nowg", Utc::now()).await.unwrap();
    let set = |n: &str| format!("/api/v1/clusters/{id}/router/{n}");
    for n in ["outside", "nowg"] {
        let (status, res) = call(&s, Method::PUT, &set(n), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{n}: {res}");
        assert_eq!(res["error"]["code"], "cluster.router_node_invalid");
    }
    let (status, res) = call(&s, Method::PUT, &set("r"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "certificate.signer_unavailable");

    store_root().await;
    // Another cluster Operation still runs: the Cluster is busy.
    let busy = operations::record("r", "cluster.activate", json!({"cluster_id": id}))
        .await
        .unwrap();
    let (status, res) = call(&s, Method::PUT, &set("r"), None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.router_busy");
    let mut done = busy;
    done.status = db::Status::Failed;
    done.finished_at = Some(Utc::now());
    db::finish_operation(&done).await.unwrap();

    let (status, res) = call(&s, Method::PUT, &set("r"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "cluster.router_set");
    assert_eq!(res["data"]["input"], json!({"cluster_id": id, "node": "r"}));
    // The node never connected: the prepare fails and no Router is recorded.
    let op = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    let c = cdb::get(id).await.unwrap().unwrap();
    assert_eq!(c.router, None);

    // A recorded Router that already serves is no change.
    cdb::set_router(id, Some("r"), Some("active"), Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::PUT, &set("r"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["meta"]["skipped"], "cluster.router_unchanged");
    // A Router node cannot leave before the Router is cleared.
    let (status, res) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/clusters/{id}/nodes/r"),
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.router_detach_forbidden");
}

#[laravel::test(app = crate::app::testing)]
async fn router_unset_needs_force_and_an_inactive_cluster(app: Application) {
    let s = state(&app).await;
    node("r", Some("192.168.6.20"), Some("10.6.0.7")).await;
    let (_, res) = create(&s, json!({"name": "lab", "tld": "test"})).await;
    let id = res["data"]["id"].as_i64().unwrap();
    let unset = format!("/api/v1/clusters/{id}/router");
    let (status, _) = call(&s, Method::DELETE, &unset, None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, res) = call(&s, Method::DELETE, &unset, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["meta"]["skipped"], "cluster.router_unchanged");
    cdb::add_member(id, "r", Utc::now()).await.unwrap();
    cdb::set_router(id, Some("r"), Some("active"), Utc::now())
        .await
        .unwrap();
    cdb::set_state(id, cdb::state::ACTIVE, Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::DELETE, &unset, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(res["error"]["code"], "cluster.active_router_required");
    cdb::set_state(id, cdb::state::INACTIVE, Utc::now())
        .await
        .unwrap();
    let (status, res) = call(&s, Method::DELETE, &unset, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "cluster.router_unset");
    // The withdraw cannot reach the node: the Router stays, marked failed.
    let op = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    let c = cdb::get(id).await.unwrap().unwrap();
    assert_eq!(
        (c.router.as_deref(), c.router_status.as_deref()),
        (Some("r"), Some("failed"))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn the_root_ca_is_public_and_its_key_never_shows(app: Application) {
    let s = state(&app).await;
    let (status, _) = call(&s, Method::GET, "/api/v1/ca/root", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (certificate, key) = ca::testing::root();
    ca::store(&certificate, &key, false).await.unwrap();
    let (status, res) = call(&s, Method::GET, "/api/v1/ca/root", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(res["data"]["certificate"], certificate.trim());
    assert_eq!(res["data"]["sha256"].as_str().unwrap().len(), 64);
    assert!(!res.to_string().contains("PRIVATE KEY"));
}

#[laravel::test(app = crate::app::testing)]
async fn node_update_sets_the_addresses_a_cluster_uses(app: Application) {
    let s = state(&app).await;
    node("a", None, None).await;
    node("b", Some("192.168.6.30"), Some("10.6.0.9")).await;
    let patch = |body: Value| call(&s, Method::PATCH, "/api/v1/nodes/a", Some(body));
    let (status, res) = patch(json!({"lan_ip": "192.168.6.31", "wireguard_ip": "10.6.0.8"})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["lan_ip"], "192.168.6.31");
    assert_eq!(res["data"]["wireguard_ip"], "10.6.0.8");
    for (body, code) in [
        (json!({"lan_ip": "192.168.6.30"}), "cluster.lan_ip_conflict"),
        (
            json!({"wireguard_ip": "10.6.0.9"}),
            "node.wireguard_ip_taken",
        ),
        (json!({"wireguard_ip": "10.7.0.9"}), "validation_failed"),
        (json!({"wireguard_ip": "10.6.0.1"}), "validation_failed"),
        (json!({"lan_ip": "nope"}), "validation_failed"),
    ] {
        let (_, res) = patch(body.clone()).await;
        assert_eq!(res["error"]["code"], code, "{body}: {res}");
    }
    let (status, res) = patch(json!({"lan_ip": "", "wireguard_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["lan_ip"], Value::Null);
    assert_eq!(res["data"]["wireguard_ip"], Value::Null);
}
