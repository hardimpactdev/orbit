//! An extension on the Gateway's real core families: `ai-router:setup` and `ai-router:destroy` over the API, with an
//! agent that carries out every order. The extension makes and removes its firewall rule, Process and Route through
//! [`crate::extension_host::GatewayHost`], with the families' own records, Operations and orders.

use std::sync::Arc;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::crypt::{Cipher, Encrypter};
use serde_json::{Value, json};

use crate::api::tests::{assert_operations_hold_none_of, call, state};
use crate::bus::fake::Agent;
use crate::db::{self, databases as ddb};

fn answer(_kind: &str, _params: &Value) -> Result<Value, String> {
    Ok(json!({}))
}

/// `beast` (10.0.0.7, app-dev) runs the collector; `shark` (10.0.0.8, database) runs Valkey `cache` on 6379.
async fn fleet(agent: &Agent) {
    let now = Utc::now();
    for (node, host, role) in [
        ("beast", "10.0.0.7", "app-dev"),
        ("shark", "10.0.0.8", "database"),
    ] {
        db::insert_node(node, host, &[], now).await.unwrap();
        db::set_role(node, role, "active", now).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        db::record_heartbeat(node, "0.1.0", now).await.unwrap();
    }
    let server = ddb::upsert_server("valkey", "redis", "shark", "8", 6379, now)
        .await
        .unwrap()
        .unwrap();
    ddb::set_server_active(server, "10.0.0.8", None, now)
        .await
        .unwrap();
    let cache = ddb::insert_database(
        &ddb::NewDatabase {
            slug: "cache",
            driver: "redis",
            server_id: server,
            database: "0",
            locale: None,
            username: "collector",
            password: "cache-secret",
        },
        now,
    )
    .await
    .unwrap()
    .unwrap();
    ddb::set_database_status(cache, "active", now)
        .await
        .unwrap();
}

#[test]
fn ai_router_setup_and_destroy_go_through_the_core_families() {
    let dir = std::env::temp_dir().join(format!("orbit-gateway-host-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        fleet(&agent).await;
        let body = json!({"node": "beast", "cache_connection": "cache",
            "cliproxy_url": "http://127.0.0.1:8317", "cliproxy_management_key": "management-secret"});

        let (status, res) = call(&s, Method::POST, "/api/v1/ai-router", Some(body.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "extension.disabled");

        let (status, _) = call(&s, Method::POST, "/api/v1/extensions/ai-router/enable", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, res) = call(&s, Method::POST, "/api/v1/ai-router", Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        let hostname = format!("collector.ai-router.{}", s.domain_suffix);
        assert_eq!(res["data"]["enabled"], true);
        assert_eq!(res["data"]["hostname"], hostname);
        assert_eq!(res["data"]["collected_at"], Value::Null);

        // The family records. Valkey's port is a database server's own port, which Orbit keeps open, so the
        // firewall family answers the collector's allow as Orbit's own access and records no rule.
        let allows = db::list_operations(
            &db::OperationFilter {
                node: Some("shark"),
                kind: Some("firewall.allow"),
                status: None,
                before: None,
            },
            10,
        )
        .await
        .unwrap();
        assert_eq!(allows.len(), 1);
        let allow = db::get_operation(allows[0].1.id).await.unwrap().unwrap();
        assert_eq!(allow.status, db::Status::Succeeded);
        assert_eq!(
            (&allow.input["port"], &allow.input["protocol"], &allow.input["source"]),
            (&json!("6379"), &json!("tcp"), &json!("10.0.0.7"))
        );
        assert_eq!(allow.result.as_ref().unwrap()["outcome"], "rule_exists");
        assert!(crate::db::firewall::list(Some("shark")).await.unwrap().is_empty());
        let owner = crate::db::processes::Owner::Node("beast".into());
        let process = crate::db::processes::find_by_name(&owner, "ai-router-collector")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(process.spec["environment"]["AI_ROUTER_MANAGEMENT_KEY"], "management-secret");
        let route = crate::db::routes::by_domain(&hostname).await.unwrap().unwrap();
        assert_eq!((route.node.as_str(), route.status.as_str()), ("beast", "active"));
        assert_eq!(route.upstream.as_deref(), Some("http://127.0.0.1:8787"));
        assert_eq!(res["data"]["process_id"], process.id);
        assert_eq!(res["data"]["route_id"], route.id);
        assert_eq!(res["data"]["firewall_rule_id"], Value::Null);
        assert!(!res.to_string().contains("secret"));

        // The API and Operations show no key or password.
        let (_, shown) = call(&s, Method::GET, &format!("/api/v1/processes/{}", process.id), None).await;
        assert!(!shown.to_string().contains("management-secret"), "{shown}");
        assert_operations_hold_none_of(&["management-secret", "cache-secret"]).await;

        // Setup again with the same input changes nothing.
        let runs = agent.runs().len();
        let (status, _) = call(&s, Method::POST, "/api/v1/ai-router", Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(agent.runs().len(), runs, "an unchanged setup sent orders");

        let (status, res) = call(&s, Method::DELETE, "/api/v1/ai-router", None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["enabled"], false);
        assert!(crate::db::firewall::list(Some("shark")).await.unwrap().is_empty());
        assert!(crate::db::processes::find_by_name(&owner, "ai-router-collector").await.unwrap().is_none());
        assert!(crate::db::routes::by_domain(&hostname).await.unwrap().is_none());
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}
