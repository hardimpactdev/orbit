use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Map, Value, json};

use crate::{
    api::{
        instances::node_services::DETACH_KIND,
        schedules::cron_to_systemd,
        tests::{TestState, call, finished, state},
    },
    bus::fake::Agent,
    db::{
        self, databases as ddb,
        instances::{self as idb, NewInstance},
        node_settings, processes as pdb, schedules as sdb,
    },
    operations::attach,
};

static ADOPT_CALLS: AtomicUsize = AtomicUsize::new(0);

fn fake_answer(kind: &str, params: &Value) -> Result<Value, String> {
    match kind {
        action::DATA_ADOPT => {
            let n = ADOPT_CALLS.fetch_add(1, Ordering::SeqCst);
            let servers = params["database_servers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|srv| {
                    json!({
                        "slug": srv["slug"],
                        "driver": srv["driver"],
                        "container": srv["container"],
                        "pid": 4100,
                        "started_at": "2026-12-07T08:00:00Z",
                        "postmaster_start_time": if srv["driver"] == "pgsql" {
                            json!("2026-12-07 08:00:01+00")
                        } else {
                            Value::Null
                        },
                    })
                })
                .collect::<Vec<_>>();
            let procs = params["processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| {
                    json!({
                        "name": p["name"],
                        "runtime": p["runtime"],
                        "runtime_unit": p["runtime_unit"],
                        "pid": 5200,
                        "started_at": "2026-12-07T08:01:00Z",
                        "status": if p["runtime"] == "docker" { "running" } else { "active" },
                    })
                })
                .collect::<Vec<_>>();
            let scheds = params["schedules"]
                .as_array()
                .unwrap()
                .iter()
                .map(|sc| {
                    json!({
                        "schedule_id": sc["schedule_id"],
                        "replace_timer": sc["replace_timer"],
                        "old_timer_state": "disabled/inactive",
                        "new_timer_state": "enabled/active",
                        "changed": n == 0,
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "database_servers": servers,
                "processes": procs,
                "schedules": scheds,
            }))
        }
        action::DATA_ADOPT_ROLLBACK => {
            let restored: Vec<Value> = params["schedules"]
                .as_array()
                .unwrap()
                .iter()
                .map(|sc| {
                    json!({
                        "schedule_id": sc["schedule_id"],
                        "replace_timer": sc["replace_timer"],
                        "old_timer_state": "enabled/active",
                    })
                })
                .collect();
            Ok(json!({"restored": restored}))
        }
        action::INSTANCE_CONNECTION_ENVIRONMENT => Ok(json!({
            "environment": {"status": "unchanged"},
            "access": {"changed": true},
        })),
        _ => Ok(json!({})),
    }
}

static FAKE_AGENT: std::sync::LazyLock<std::sync::Arc<Agent>> =
    std::sync::LazyLock::new(|| Agent::new(fake_answer));

fn app_with_fake_agent() -> Application {
    crate::app::testing_with(|s| {
        s.bus = std::sync::Arc::new(
            crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix)
                .with_agent(std::sync::Arc::clone(&FAKE_AGENT)),
        );
    })
}

async fn online_node(name: &str, host: &str, lan_ip: Option<&str>, roles: &[&str]) {
    let roles: Vec<String> = roles.iter().map(|r| (*r).to_owned()).collect();
    let now = Utc::now();
    db::insert_node(name, host, &roles, now).await.unwrap();
    for r in &roles {
        db::set_role(name, r, "active", now).await.unwrap();
    }
    if let Some(lan) = lan_ip {
        node_settings::set_lan_ip(name, Some(lan)).await.unwrap();
    }
    db::record_seal_key(name, &FAKE_AGENT.seal_key(name))
        .await
        .unwrap();
    db::test_heartbeat(name, now).await.unwrap();
}

async fn active_instance(s: &TestState, node: &str, slug: &str) -> i64 {
    let (code, body) = call(
        s,
        Method::POST,
        "/api/v1/projects",
        Some(json!({
            "slug": slug,
            "name": slug,
            "type": "laravel-app",
            "source_access": "none",
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CREATED, "{body}");
    let project_id = body["data"]["id"].as_i64().unwrap();
    let i = idb::insert(
        &NewInstance {
            project_id,
            node: node.into(),
            name: "prod".into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    idb::set_status(i.id, idb::status::ACTIVE, Utc::now())
        .await
        .unwrap();
    i.id
}

#[test]
fn cron_to_systemd_converts_services_schedules() {
    assert_eq!(
        cron_to_systemd("30 2 * * *").as_deref(),
        Some("*-*-* 02:30:00")
    );
    assert_eq!(
        cron_to_systemd("0 4 * * *").as_deref(),
        Some("*-*-* 04:00:00")
    );
    assert_eq!(
        cron_to_systemd("17 3 * * *").as_deref(),
        Some("*-*-* 03:17:00")
    );
    assert_eq!(
        cron_to_systemd("* * * * *").as_deref(),
        Some("*-*-* *:*:00")
    );
    assert_eq!(
        cron_to_systemd("*/5 * * * *").as_deref(),
        Some("*-*-* *:0/5:00")
    );
    assert_eq!(cron_to_systemd("*-*-* *:*:00"), None);
}

#[laravel::test(app = app_with_fake_agent)]
async fn node_lan_ip_update_and_same_subnet_routing(app: Application) {
    let s = state(&app).await;
    online_node("services", "10.44.0.3", None, &["database"]).await;
    online_node("app-prod", "10.44.0.4", Some("10.0.0.4"), &["app-prod"]).await;
    online_node("other-dc", "10.44.0.9", Some("192.168.6.20"), &["app-dev"]).await;

    let (code, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/services",
        Some(json!({"lan_ip": "10.0.0.6"})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["lan_ip"], "10.0.0.6");

    let now = Utc::now();
    let (srv_id, _) = ddb::upsert_adopted_server(
        &ddb::AdoptedServer {
            slug: "services-postgres",
            driver: "pgsql",
            node: "services",
            tag: "18",
            port: 5434,
            address: "10.44.0.3",
            lan_address: Some("10.0.0.6"),
            bridge_address: None,
            container_name: "orbit-process-245-services-postgres",
            root_password: None,
            default_open: false,
        },
        now,
    )
    .await
    .unwrap();
    let srv = ddb::get_server_by_id(srv_id).await.unwrap().unwrap();
    assert_eq!(
        attach::server_address_for_network("app-prod", Some("10.0.0.4"), &srv, None)
            .unwrap()
            .to_string(),
        "10.0.0.6"
    );
    assert_eq!(
        attach::server_address_for_network("app-prod", Some("10.0.0.4"), &srv, Some("wireguard"))
            .unwrap()
            .to_string(),
        "10.44.0.3"
    );
    assert_eq!(
        attach::server_address_for_network("other-dc", Some("192.168.6.20"), &srv, None)
            .unwrap()
            .to_string(),
        "10.44.0.3"
    );
    let (code, body) = call(
        &s,
        Method::PATCH,
        "/api/v1/nodes/services",
        Some(json!({"lan_ip": null})),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{body}");
    assert!(body["data"]["lan_ip"].is_null());
}

#[laravel::test(app = app_with_fake_agent)]
async fn prod_data_adopt_is_idempotent_redacts_secrets_and_rolls_back(app: Application) {
    ADOPT_CALLS.store(0, Ordering::SeqCst);
    let s = state(&app).await;
    online_node("services", "10.44.0.3", Some("10.0.0.6"), &["database"]).await;
    online_node("app-prod", "10.44.0.4", Some("10.0.0.4"), &["app-prod"]).await;

    let pg_pw = "pg-hauzer-super-secret-123";
    let ps_pw = "pg-ps-hauzer-repl-secret-456";
    let vk_pw = "valkey-hauzer-secret-789";
    let sched_cmd = "flock -n /tmp/ps.lock docker exec ps compact --token=sched-secret-999";

    let manifest = json!({
        "database_servers": [
            {
                "slug": "services-postgres",
                "driver": "pgsql",
                "container": "orbit-process-245-services-postgres",
                "tag": "18",
                "port": 5434,
                "address": "10.44.0.3",
                "lan_address": "10.0.0.6",
                "databases": [
                    {
                        "slug": "hauzer",
                        "database": "hauzer",
                        "locale": "C.UTF-8",
                        "username": "hauzer",
                        "password": pg_pw,
                        "users": [
                            {"username": "ps_hauzer", "password": ps_pw, "read_only": true, "replication": true}
                        ]
                    },
                    {
                        "slug": "device-catalog",
                        "database": "device_catalog",
                        "locale": "C.UTF-8",
                        "username": "device_catalog",
                        "password": "device-cat-owner-secret"
                    },
                    {
                        "slug": "device-catalog-reader",
                        "database": "device_catalog",
                        "username": "hauzer_device_catalog_reader",
                        "password": "device-cat-reader-secret"
                    }
                ]
            },
            {
                "slug": "services-valkey",
                "driver": "redis",
                "container": "orbit-process-162-valkey",
                "tag": "8.1",
                "port": 6379,
                "address": "10.44.0.3",
                "lan_address": "10.0.0.6",
                "root_password": "valkey-root-secret-000",
                "default_open": false,
                "databases": [
                    {
                        "slug": "hauzer-prod-valkey",
                        "database": "",
                        "username": "hauzer-prod-valkey",
                        "password": vk_pw
                    },
                    {
                        "slug": "mealou-prod-valkey",
                        "database": "",
                        "username": "mealou-prod-valkey",
                        "password": "valkey-mealou-secret-111"
                    }
                ]
            }
        ],
        "processes": [
            {
                "name": "powersync-hauzer",
                "runtime": "docker",
                "runtime_unit": "orbit-process-268-powersync-hauzer",
                "desired_state": "running",
                "spec": {
                    "image": "journeyapps/powersync-service@sha256:4b5b7d70f63c5cb5afdc680f5cdbacdcbc33cbf5f8fb55b001da263d7da75866",
                    "ports": ["10.44.0.3:8093:8080/tcp", "10.0.0.6:8093:8080/tcp"],
                    "environment": {"POWERSYNC_SYNC_CONFIG_B64": "env-secret-value-xyz"}
                }
            },
            {
                "name": "mealou-food-import",
                "runtime": "systemd",
                "runtime_unit": "orbit-process-301-mealou-food-import.service",
                "desired_state": "running",
                "spec": {
                    "command": ["/usr/local/bin/food-import"]
                }
            }
        ],
        "schedules": [
            {
                "name": "powersync-hauzer-compact",
                "calendar": "17 3 * * *",
                "command": sched_cmd,
                "timeout_seconds": 1800,
                "working_directory": "/",
                "user": "orbit",
                "desired_timer_state": "enabled",
                "replace_timer": "orbit-schedule-c647a61a-d389-4523-be3e-52638fbee803.timer"
            }
        ]
    });

    // 1. First adoption succeeds and records everything.
    let (code, body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/services/data/adopt",
        Some(manifest.clone()),
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{body}");
    let op = finished(&s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["changed"], true);
    assert_eq!(
        op["result"]["database_servers"].as_array().unwrap().len(),
        2
    );
    assert_eq!(op["result"]["databases"].as_array().unwrap().len(), 5);
    assert_eq!(op["result"]["processes"].as_array().unwrap().len(), 2);
    assert_eq!(op["result"]["schedules"].as_array().unwrap().len(), 1);
    assert_eq!(op["result"]["schedules"][0]["calendar"], "*-*-* 03:17:00");

    // Secrets never appear in Operation input/result or GET /nodes/services/data or raw SQLite.
    let op_text = serde_json::to_string(&op).unwrap();
    for secret in [pg_pw, ps_pw, vk_pw, sched_cmd, "env-secret-value-xyz"] {
        assert!(!op_text.contains(secret), "secret leaked in op: {secret}");
    }
    let (code, show_body) = call(&s, Method::GET, "/api/v1/nodes/services/data", None).await;
    assert_eq!(code, StatusCode::OK, "{show_body}");
    let show_text = serde_json::to_string(&show_body).unwrap();
    for secret in [pg_pw, ps_pw, vk_pw, sched_cmd, "env-secret-value-xyz"] {
        assert!(
            !show_text.contains(secret),
            "secret leaked in show: {secret}"
        );
    }
    let raw_pw: String = db::sql("SELECT password FROM database_connections WHERE slug = 'hauzer'")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(
        !raw_pw.contains(pg_pw),
        "password must be encrypted in SQLite"
    );

    // 2. Running the import twice changes nothing!
    let (code, body2) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/services/data/adopt",
        Some(manifest),
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{body2}");
    let op2 = finished(&s, body2["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op2["status"], "succeeded", "{op2}");
    assert_eq!(op2["result"]["changed"], false, "{op2}");
    assert_eq!(
        op["result"]["schedules"][0]["id"],
        op2["result"]["schedules"][0]["id"]
    );

    // 3. Adopted database server cannot be destroyed via database:server:destroy.
    let (code, err) = call(
        &s,
        Method::DELETE,
        "/api/v1/database-servers/services-postgres",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["error"]["code"], "database.server_adopted");

    // 4. instance:node-service:attach / list / guards / detach against adopted PowerSync Process.
    let ps_proc_id = op["result"]["processes"][0]["id"].as_i64().unwrap();
    let inst_id = active_instance(&s, "app-prod", "hauzer").await;

    let (code, attached) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst_id}/node-service-targets"),
        Some(json!({
            "process_id": ps_proc_id,
            "port": 8093,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "POWERSYNC_PORT",
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{attached}");
    assert_eq!(attached["data"]["changed"], true);
    let target_id = attached["data"]["id"].as_i64().unwrap();

    // Idempotent duplicate attach.
    let (code, dup) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst_id}/node-service-targets"),
        Some(json!({
            "process_id": ps_proc_id,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "POWERSYNC_PORT",
        })),
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{dup}");
    assert_eq!(dup["data"]["changed"], false);
    assert_eq!(
        dup["data"]["reason_code"],
        "instance.node_service_target_unchanged"
    );

    // Conflicting key refused with 409.
    let (code, conf) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{inst_id}/node-service-targets"),
        Some(json!({
            "process_id": ps_proc_id,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "OTHER_PORT",
        })),
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{conf}");
    assert_eq!(
        conf["error"]["code"],
        "instance.node_service_environment_conflict"
    );

    // List returns the target.
    let (code, listed) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{inst_id}/node-service-targets"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    // Container access includes the PowerSync LAN endpoint 10.0.0.6:8093!
    let inst = idb::get(inst_id).await.unwrap().unwrap();
    let access = attach::current_access(&inst, "omega").await.unwrap();
    assert!(
        access["endpoints"]
            .as_array()
            .unwrap()
            .contains(&json!({"address": "10.0.0.6", "port": 8093})),
        "expected LAN PowerSync endpoint in {access}"
    );

    // Process stop & destroy & data rollback are all refused while attached!
    let (code, stop_err) = call(
        &s,
        Method::POST,
        &format!("/api/v1/processes/{ps_proc_id}/stop"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{stop_err}");
    assert_eq!(
        stop_err["error"]["code"],
        "process.node_service_endpoint_in_use"
    );

    let (code, del_err) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/processes/{ps_proc_id}"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{del_err}");
    assert_eq!(
        del_err["error"]["code"],
        "process.required_by_instance_node_service"
    );

    let (code, rb_err) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/services/data/rollback",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::CONFLICT, "{rb_err}");
    assert_eq!(rb_err["error"]["code"], "data.adopt_in_use");

    // Detach via DELETE -> Operation instance.node_service_detach.
    let (code, det_body) = call(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{inst_id}/node-service-targets/{target_id}"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{det_body}");
    assert_eq!(det_body["data"]["kind"], DETACH_KIND);
    let det_op = finished(&s, det_body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(det_op["status"], "succeeded", "{det_op}");
    assert_eq!(det_op["result"]["detached"], true);

    let (code, listed) = call(
        &s,
        Method::GET,
        &format!("/api/v1/instances/{inst_id}/node-service-targets"),
        None,
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    assert!(listed["data"].as_array().unwrap().is_empty());

    // 5. Rollback now succeeds: restores old timer and forgets all adopted Omega records.
    let (code, rb_body) = call(
        &s,
        Method::POST,
        "/api/v1/nodes/services/data/rollback",
        None,
    )
    .await;
    assert_eq!(code, StatusCode::ACCEPTED, "{rb_body}");
    let rb_op = finished(&s, rb_body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(rb_op["status"], "succeeded", "{rb_op}");
    assert_eq!(rb_op["result"]["removed_database_servers"], 2);
    assert_eq!(rb_op["result"]["removed_processes"], 2);
    assert_eq!(rb_op["result"]["removed_schedules"], 1);
    assert!(
        ddb::list_adopted_servers_on_node("services")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        pdb::list_adopted_on_node("services")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        sdb::list_adopted_on_node("services")
            .await
            .unwrap()
            .is_empty()
    );
}
