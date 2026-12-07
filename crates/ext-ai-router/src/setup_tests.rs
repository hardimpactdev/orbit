use std::time::Duration;

use laravel::Application;
use serde_json::{Value, json};

use super::*;
use crate::testing::{FakeHost, node, valkey};

/// Tests in parallel wait for each other's runs; a test's own Operations end at once or stay running.
const WAIT: Timing = Timing {
    lock: Duration::from_secs(30),
    each: Duration::from_millis(300),
};

fn body() -> Value {
    json!({
        "node": "beast",
        "cache_connection": "cache",
        "cliproxy_url": "http://127.0.0.1:8317/",
        "cliproxy_management_key": "management-secret",
    })
}

async fn set_up(host: &FakeHost, body: Value) -> HostResult<Status> {
    run_setup(host, input(&body)?, WAIT).await
}

fn calls_of(host: &FakeHost, kind: &str) -> Vec<Value> {
    host.state()
        .calls
        .iter()
        .filter(|c| c.0 == kind)
        .map(|c| c.2.clone())
        .collect()
}

#[test]
fn input_takes_orbits_fields_and_refuses_the_rest() {
    let ok = input(&body()).unwrap();
    assert_eq!(ok.router_url, "http://127.0.0.1:8317");
    assert_eq!(ok.management_key.expose(), "management-secret");
    assert_eq!(ok.client_key, None);
    for (change, field) in [
        (json!({"node": null}), "node"),
        (json!({"cache_connection": 5}), "cache_connection"),
        (json!({"cliproxy_url": "ftp://x"}), "cliproxy_url"),
        (json!({"cliproxy_url": "http://u:p@x:1"}), "cliproxy_url"),
        (
            json!({"cliproxy_management_key": "a\nb"}),
            "cliproxy_management_key",
        ),
        (json!({"extra": 1}), "extra"),
    ] {
        let mut b = body();
        for (k, v) in change.as_object().unwrap() {
            b[k] = v.clone();
        }
        let err = input(&b).unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (422, "validation_failed"),
            "{change}"
        );
        assert!(err.message.contains(field), "{}", err.message);
        assert!(!err.message.contains("management-secret"));
    }
}

#[laravel::test(app = crate::testing::app)]
async fn setup_creates_the_firewall_rule_process_and_route_through_core(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    let status = set_up(&host, body()).await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.hostname, "collector.ai-router.orbit");
    assert_eq!(status.node.as_deref(), Some("beast"));
    assert_eq!(
        host.kinds(),
        ["firewall.allow", "process.create", "route.create"]
    );

    // Valkey on shark lets the collector node in on Valkey's port, over TCP.
    let calls = host.state().calls.clone();
    assert_eq!(calls[0].1, "shark");
    assert_eq!(
        calls[0].2,
        json!({"action": "allow", "port": "6379", "protocol": "tcp", "source": "192.168.6.10", "label": FIREWALL_LABEL})
    );

    // The collector runs as a node Process with its whole configuration in its environment.
    let process = &calls[1].2;
    assert_eq!(process["target_type"], "node");
    assert_eq!(process["target_id"], "beast");
    assert_eq!(process["name"], PROCESS_NAME);
    assert_eq!(process["command"], json!([COLLECTOR_EXECUTABLE]));
    let env = &process["environment"];
    assert_eq!(env["AI_ROUTER_PORT"], "8787");
    assert_eq!(env["AI_ROUTER_CACHE_HOST"], "192.168.6.40");
    assert_eq!(env["AI_ROUTER_CACHE_PORT"], "6379");
    assert_eq!(env["AI_ROUTER_CACHE_USERNAME"], "collector");
    assert_eq!(env["AI_ROUTER_CACHE_PASSWORD"], "cache-secret");
    assert_eq!(env["AI_ROUTER_CLIPROXY_URL"], "http://127.0.0.1:8317");
    assert_eq!(env["AI_ROUTER_MANAGEMENT_KEY"], "management-secret");
    let read = env["AI_ROUTER_READ_TOKEN"].as_str().unwrap();
    let control = env["AI_ROUTER_CONTROL_TOKEN"].as_str().unwrap();
    assert_eq!((read.len(), control.len()), (48, 48));
    assert_ne!(read, control);

    // The Route proxies the hostname to the collector's loopback port on the collector node.
    assert_eq!(
        calls[2].2,
        json!({"domain": "collector.ai-router.orbit", "node": "beast", "upstream": "http://127.0.0.1:8787"})
    );

    // The setup keeps its secrets encrypted and the ids of what it made.
    let setup = require(&host).await.unwrap();
    assert_eq!(setup.read_token().expose(), read);
    assert_eq!(setup.control_token().expose(), control);
    assert_eq!(setup.management_key().expose(), "management-secret");
    assert!(setup.complete());
    assert_eq!(status.process_id, setup.process_id);
    assert_eq!(status.route_id, setup.route_id);
    assert_eq!(status.firewall_rule_id, setup.firewall_rule_id);
    let stored: String = laravel::db::default_connection()
        .unwrap()
        .query("SELECT management_key || read_token || control_token FROM ai_router_setups")
        .scalar()
        .await
        .unwrap()
        .unwrap();
    for secret in ["management-secret", read, control] {
        assert!(!stored.contains(secret), "a secret is stored in plain text");
    }
}

#[laravel::test(app = crate::testing::app)]
async fn setup_again_keeps_current_records_and_tokens_and_replaces_a_changed_process(
    app: Application,
) {
    let _ = app;
    let host = FakeHost::fleet();
    set_up(&host, body()).await.unwrap();
    let first = require(&host).await.unwrap();

    set_up(&host, body()).await.unwrap();
    assert_eq!(host.kinds().len(), 3, "an unchanged setup changes nothing");

    let mut changed = body();
    changed["cliproxy_management_key"] = json!("rotated");
    set_up(&host, changed).await.unwrap();
    assert_eq!(
        host.kinds()[3..],
        ["process.destroy", "process.create"],
        "a new key replaces only the Process"
    );
    let second = require(&host).await.unwrap();
    assert_eq!(second.read_token(), first.read_token());
    assert_eq!(second.control_token(), first.control_token());
    assert_eq!(second.route_id, first.route_id);
    assert_ne!(second.process_id, first.process_id);
    let env = &calls_of(&host, "process.create")[1]["environment"];
    assert_eq!(env["AI_ROUTER_MANAGEMENT_KEY"], "rotated");
    assert_eq!(env["AI_ROUTER_READ_TOKEN"], first.read_token().expose());
}

#[laravel::test(app = crate::testing::app)]
async fn a_collector_next_to_valkey_or_on_a_protected_port_needs_no_rule(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    host.state().connections.insert(
        "local".into(),
        valkey("local", "beast", "192.168.6.10", 6379),
    );
    host.state()
        .nodes
        .get_mut("beast")
        .unwrap()
        .roles
        .push("database".into());
    let mut b = body();
    b["cache_connection"] = json!("local");
    let status = set_up(&host, b).await.unwrap();
    assert_eq!(host.kinds(), ["process.create", "route.create"]);
    assert_eq!(status.firewall_rule_id, None);

    let host = FakeHost::fleet();
    host.state().protected_ports.push("6379".into());
    let status = set_up(&host, body()).await.unwrap();
    assert_eq!(host.kinds()[0], "firewall.allow");
    assert_eq!(status.firewall_rule_id, None);
    assert!(status.enabled);
}

#[laravel::test(app = crate::testing::app)]
async fn setup_refuses_a_node_or_cache_it_cannot_use(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    let mut mac = node("mac", "192.168.6.2", &[]);
    mac.platform = "macos".into();
    let mut offline = node("off", "192.168.6.3", &[]);
    offline.online = false;
    let mut public = node("pub", "203.0.113.1", &[]);
    public.private_address = None;
    for n in [mac, offline, public] {
        host.state().nodes.insert(n.name.clone(), n);
    }
    for name in ["missing", "mac", "off", "pub"] {
        let mut b = body();
        b["node"] = json!(name);
        let err = set_up(&host, b).await.unwrap_err();
        assert_eq!(
            (err.status, err.code),
            (422, "ai_router.node_invalid"),
            "{name}"
        );
    }

    let mut pg = valkey("pg", "shark", "192.168.6.40", 5432);
    pg.driver = "pgsql".into();
    let unplaced = valkey("unplaced", "beast", "192.168.6.10", 6379);
    let mut starting = valkey("starting", "shark", "192.168.6.40", 6380);
    starting.status = "pending".into();
    for c in [pg, unplaced, starting] {
        host.state().connections.insert(c.slug.clone(), c);
    }
    for (slug, code) in [
        ("nope", "ai_router.cache_missing"),
        ("pg", "ai_router.cache_invalid"),
        ("unplaced", "ai_router.cache_unplaced"),
        ("starting", "ai_router.cache_unplaced"),
    ] {
        let mut b = body();
        b["cache_connection"] = json!(slug);
        let err = set_up(&host, b).await.unwrap_err();
        assert_eq!((err.status, err.code), (422, code), "{slug}");
    }
    assert!(host.kinds().is_empty(), "a refused setup starts nothing");
    assert_eq!(current(&host).await.unwrap(), None);
}

#[laravel::test(app = crate::testing::app)]
async fn setup_refuses_a_hostname_or_process_name_it_does_not_own(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    host.route_create(
        json!({"domain": "collector.ai-router.orbit", "node": "beast", "upstream": "http://x"}),
    )
    .await
    .unwrap();
    let err = set_up(&host, body()).await.unwrap_err();
    assert_eq!((err.status, err.code), (409, "ai_router.hostname_taken"));

    let host = FakeHost::fleet();
    host.process_create(json!({"target_id": "beast", "name": PROCESS_NAME}))
        .await
        .unwrap();
    let err = set_up(&host, body()).await.unwrap_err();
    assert_eq!((err.status, err.code), (409, "ai_router.process_taken"));
    assert_eq!(host.kinds(), ["process.create"]);
}

#[laravel::test(app = crate::testing::app)]
async fn a_failed_or_running_collector_operation_is_named_and_setup_again_finishes(
    app: Application,
) {
    let _ = app;
    let host = FakeHost::fleet();
    host.state().outcomes.insert("process.create", "failed");
    let err = set_up(&host, body()).await.unwrap_err();
    assert_eq!((err.status, err.code), (502, "ai_router.collector_failed"));
    let details = err.details.unwrap();
    assert!(details["operation_id"].is_string());
    assert_eq!(details["error_code"], "process.create failed");
    assert!(!require(&host).await.unwrap().complete());
    assert!(!status(&host).await.unwrap().enabled);

    // Setup again replaces the failed Process and publishes the Route.
    host.state().outcomes.clear();
    let done = set_up(&host, body()).await.unwrap();
    assert!(done.enabled);
    assert_eq!(
        host.kinds(),
        [
            "firewall.allow",
            "process.create",
            "process.destroy",
            "process.create",
            "route.create"
        ]
    );

    let host = FakeHost::fleet();
    host.state().outcomes.insert("route.create", "running");
    let err = set_up(&host, body()).await.unwrap_err();
    assert_eq!(
        (err.status, err.code),
        (409, "ai_router.caddy_publication_pending")
    );
    assert!(err.details.unwrap()["operation_id"].is_string());
    // The pending Route is recorded, so destroy can still remove it.
    assert!(require(&host).await.unwrap().route_id.is_some());
}

#[laravel::test(app = crate::testing::app)]
async fn setup_on_another_node_needs_a_destroy_first(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    host.state()
        .nodes
        .insert("sabre".into(), node("sabre", "192.168.6.30", &[]));
    set_up(&host, body()).await.unwrap();
    let mut b = body();
    b["node"] = json!("sabre");
    let err = set_up(&host, b).await.unwrap_err();
    assert_eq!((err.status, err.code), (409, "ai_router.node_changed"));
}

#[laravel::test(app = crate::testing::app)]
async fn destroy_removes_what_setup_made_and_the_secrets(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    let none = run_destroy(&host, WAIT).await.unwrap();
    assert!(!none.enabled);
    assert!(
        host.kinds().is_empty(),
        "nothing to destroy changes nothing"
    );

    set_up(&host, body()).await.unwrap();
    host.state().dependents.push("tasks".into());
    let err = run_destroy(&host, WAIT).await.unwrap_err();
    assert_eq!((err.status, err.code), (409, "extension.required"));
    assert!(current(&host).await.unwrap().is_some());

    host.state().dependents.clear();
    let gone = run_destroy(&host, WAIT).await.unwrap();
    assert!(!gone.enabled);
    assert_eq!(gone.node, None);
    assert_eq!(
        host.kinds()[3..],
        ["process.destroy", "route.destroy", "firewall.remove"]
    );
    {
        let s = host.state();
        assert!(s.processes.is_empty() && s.routes.is_empty() && s.rules.is_empty());
    }
    assert_eq!(current(&host).await.unwrap(), None);
    let err = require(&host).await.unwrap_err();
    assert_eq!((err.status, err.code), (409, "ai_router.disabled"));
}

#[laravel::test(app = crate::testing::app)]
async fn one_setup_or_destroy_runs_at_a_time(app: Application) {
    let _ = app;
    let host = FakeHost::fleet();
    let short = Timing {
        lock: Duration::from_millis(50),
        ..WAIT
    };
    let held = LIFECYCLE.lock().await;
    let err = run_setup(&host, input(&body()).unwrap(), short)
        .await
        .unwrap_err();
    assert_eq!((err.status, err.code), (409, "operation.target_busy"));
    let err = run_destroy(&host, short).await.unwrap_err();
    assert_eq!(err.code, "operation.target_busy");
    drop(held);
    assert!(host.kinds().is_empty());
}

#[laravel::test(app = crate::testing::app)]
async fn status_reads_collected_at_from_valkey_and_null_when_it_cannot(app: Application) {
    let _ = app;
    let server = crate::valkey::tests::Server::start().await;
    let host = FakeHost::fleet();
    host.state().connections.insert(
        "cache".into(),
        valkey("cache", "shark", "127.0.0.1", server.port),
    );
    set_up(&host, body()).await.unwrap();
    assert_eq!(status(&host).await.unwrap().collected_at, None);
    server.values.lock().unwrap().insert(
        crate::keys::SNAPSHOT.into(),
        json!({"accounts": [], "providers": [], "collected_at": "2026-12-07T10:00:00Z"})
            .to_string(),
    );
    let s = status(&host).await.unwrap();
    assert_eq!(s.collected_at.as_deref(), Some("2026-12-07T10:00:00Z"));
    let shown = s.to_json().to_string();
    assert!(!shown.contains("management-secret") && !shown.contains("cache-secret"));

    host.state().connections.get_mut("cache").unwrap().port = 1;
    assert_eq!(status(&host).await.unwrap().collected_at, None);
}

#[test]
fn a_loopback_router_url_is_reached_at_the_collector_nodes_private_address() {
    let beast = node("beast", "192.168.6.10", &[]);
    assert_eq!(
        reachable_origin("http://127.0.0.1:8317", Some(&beast)).unwrap(),
        "http://192.168.6.10:8317"
    );
    assert_eq!(
        reachable_origin("http://localhost:8317/v0", Some(&beast)).unwrap(),
        "http://192.168.6.10:8317"
    );
    assert_eq!(
        reachable_origin("https://router.example:9000", None).unwrap(),
        "https://router.example:9000"
    );
    assert_eq!(
        reachable_origin("http://[::1]:8317", None)
            .unwrap_err()
            .code,
        "ai_router.node_invalid"
    );
}
