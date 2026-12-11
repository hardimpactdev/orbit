use std::future::ready;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::{
    api::tests::{GatewayRequests, TestState, call, state},
    db::{self, clusters},
    realtime::{self, ClusterChange},
};

const CLUSTERS: &str = "/api/v1/clusters";

const NODE_A: &str = "/api/v1/clusters/1/nodes/a";

async fn node(name: &str, lan_ip: Option<&str>) {
    db::insert_node(name, "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")
        .unwrap()
        .bind(name)
        .bind(lan_ip)
        .statement()
        .await
        .unwrap();
}

async fn create(s: &TestState, body: Value) -> Value {
    let (status, response) = call(s, Method::POST, CLUSTERS, Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{response}");
    response["data"].clone()
}

async fn refuse(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
    expected: StatusCode,
    code: &str,
) {
    let (status, response) = call(s, method, path, body).await;
    assert_eq!(status, expected, "{path}: {response}");
    assert_eq!(response["error"]["code"], code, "{path}: {response}");
}

async fn keyed(
    s: &TestState,
    method: Method,
    path: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = s.app.request(method, path).header("idempotency-key", key);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_keyed_retries_replay_the_committed_response_after_deletion(app: Application) {
    let s = state(&app).await;
    let body = json!({"name": "Lab"});
    let one = keyed(&s, Method::POST, CLUSTERS, "create", Some(body.clone()));
    let two = keyed(&s, Method::POST, CLUSTERS, "create", Some(body.clone()));
    let (created, replay) = tokio::join!(one, two);
    assert_eq!(created.0, StatusCode::CREATED, "{created:?}");
    assert_eq!(created, replay);
    assert_eq!(clusters::list().await.unwrap().len(), 1);
    let (status, conflict) = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "create",
        Some(json!({"name": "Other"})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["code"], "cluster.idempotency_conflict");

    let path = "/api/v1/clusters/1";
    let deleted = keyed(&s, Method::DELETE, path, "delete", None).await;
    assert_eq!(deleted.0, StatusCode::OK);
    assert_eq!(
        keyed(&s, Method::DELETE, path, "delete", None).await,
        deleted
    );
    assert_eq!(
        keyed(&s, Method::POST, CLUSTERS, "create", Some(body)).await,
        created
    );
    assert!(clusters::list().await.unwrap().is_empty());

    assert_eq!(
        keyed(&s, Method::POST, CLUSTERS, "invalid-first", Some(json!({})))
            .await
            .0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let next = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "invalid-first",
        Some(json!({"name": "New"})),
    )
    .await;
    assert_eq!(next.0, StatusCode::CREATED);
    assert_ne!(next.1["data"]["id"], deleted.1["data"]["id"]);
}

#[laravel::test(app = crate::app::testing)]
async fn cluster_events_publish_committed_snapshots_and_audit_records_targets(app: Application) {
    let s = state(&app).await;
    node("a", None).await;
    realtime::drain(&s, |_, _| ready(true)).await;

    let rolled_back: db::Result<()> = db::transaction(async |_| {
        let id = clusters::insert(
            &clusters::Fields {
                name: "rollback".into(),
                ..Default::default()
            },
            Utc::now(),
        )
        .await?;
        realtime::cluster_changed(&clusters::get(id).await?.unwrap(), ClusterChange::Created)
            .await?;
        assert_eq!(realtime::drain(&s, |_, _| ready(true)).await, 0);
        Err(laravel::Error::msg("test rollback"))
    })
    .await;
    assert!(rolled_back.is_err());
    assert_eq!(realtime::drain(&s, |_, _| ready(true)).await, 0);

    let created = create(&s, json!({"name": "Lab", "tld": "test"})).await;
    let (status, added) = call(&s, Method::PUT, NODE_A, None).await;
    assert_eq!(status, StatusCode::OK);
    call(&s, Method::PUT, NODE_A, None).await;
    let (status, removed) = call(&s, Method::DELETE, NODE_A, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&s, Method::DELETE, "/api/v1/clusters/1", None).await;
    assert_eq!(status, StatusCode::OK);

    let mut events = Vec::new();
    realtime::drain(&s, |subject, bytes| {
        if subject.starts_with("orbit.events.cluster.") {
            let event: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(event["id"], created["id"]);
            assert_eq!(
                subject,
                format!("orbit.events.{}", event["type"].as_str().unwrap())
            );
            events.push((
                event["type"].as_str().unwrap().to_owned(),
                event["data"].clone(),
            ));
        }
        ready(true)
    })
    .await;
    assert_eq!(
        events,
        [
            ("cluster.created".into(), created),
            ("cluster.updated".into(), added["data"].clone()),
            ("cluster.updated".into(), removed["data"].clone()),
            ("cluster.deleted".into(), json!({"id": 1, "name": "Lab"})),
        ],
    );

    let (status, activities) = call(
        &s,
        Method::GET,
        "/api/v1/activities?target_type=cluster&target_id=1",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activities}");
    let rows = activities["data"].as_array().unwrap();
    let row = |command: &str| rows.iter().find(|row| row["command"] == command).unwrap();
    assert_eq!(row("cluster:create")["status"], "succeeded");
    assert_eq!(row("cluster:node:add")["target_node"], "a");
    for (command, input) in [
        ("cluster:create", json!({"name": "Lab", "tld": "test"})),
        ("cluster:node:remove", json!({"force": true})),
    ] {
        let id = row(command)["id"].as_i64().unwrap();
        let (status, activity) =
            call(&s, Method::GET, &format!("/api/v1/activities/{id}"), None).await;
        assert_eq!(status, StatusCode::OK, "{activity}");
        assert_eq!(activity["data"]["properties"]["input"], input);
    }
    assert_eq!(row("cluster:destroy")["status"], "succeeded");
}

#[laravel::test(app = crate::app::testing_mcp)]
async fn cluster_tools_dispatch_through_gateway_access_and_openapi(app: Application) {
    let s = state(&app).await;
    let unknown = laravel::testing::MakesHttpRequests::get(&app, CLUSTERS).await;
    assert_eq!(unknown.status(), StatusCode::FORBIDDEN);
    let spec: Value =
        serde_json::from_str(include_str!("../../../../../docs/openapi.json")).unwrap();
    let paths = spec["paths"].as_object().unwrap();
    let cluster_paths: Vec<_> = paths
        .iter()
        .filter(|(path, _)| path.starts_with(CLUSTERS))
        .collect();
    assert_eq!(
        cluster_paths
            .iter()
            .map(|(_, item)| item.as_object().unwrap().len())
            .sum::<usize>(),
        11
    );
    for endpoint in crate::api::idempotency::CLUSTER_ENDPOINTS {
        let operation = cluster_paths
            .iter()
            .find_map(|(path, item)| {
                (crate::api::tests::path_shape(path) == endpoint.path)
                    .then(|| &item[endpoint.method.to_lowercase()])
                    .filter(|op| op.is_object())
            })
            .unwrap();
        assert!(
            operation["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["$ref"] == "#/components/parameters/IdempotencyKey")
        );
        assert_eq!(
            operation["responses"].get("202").is_some(),
            matches!(
                operation["operationId"].as_str(),
                Some(
                    "cluster-activate"
                        | "cluster-deactivate"
                        | "cluster-node-add"
                        | "cluster-node-remove"
                        | "cluster-router-set"
                        | "cluster-router-unset"
                )
            )
        );
    }

    let tools = s
        .app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .await;
    let tools: Value = serde_json::from_str(&tools.text()).unwrap();
    let tools = tools["result"]["tools"].as_array().unwrap();
    for (name, field) in [
        ("cluster-router-set", "node"),
        ("cluster-router-unset", "force"),
    ] {
        let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
        assert!(tool["inputSchema"]["properties"][field].is_object());
    }

    let response = s
        .app
        .post("/mcp")
        .header("idempotency-key", "from-mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "cluster-create", "arguments": {"name": "MCP Lab"}}
        }))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let reply: Value = serde_json::from_str(&response.text()).unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let body: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["data"]["name"], "MCP Lab");
    let (status, replay) = keyed(
        &s,
        Method::POST,
        CLUSTERS,
        "from-mcp",
        Some(json!({"name": "MCP Lab"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(replay, body);
}

#[laravel::test(app = crate::app::testing)]
async fn an_active_cluster_without_a_router_refuses_private_routes(app: Application) {
    let s = state(&app).await;
    node("a", None).await;
    db::set_role("a", "app-dev", "active", Utc::now())
        .await
        .unwrap();
    crate::presence::test_seen("a", "0.1.0", Utc::now())
        .await
        .unwrap();
    create(&s, json!({"name": "Lab"})).await;
    assert_eq!(call(&s, Method::PUT, NODE_A, None).await.0, StatusCode::OK);
    assert_eq!(
        call(&s, Method::POST, "/api/v1/clusters/1/activate", None)
            .await
            .0,
        StatusCode::OK
    );
    refuse(
        &s,
        Method::POST,
        "/api/v1/routes",
        Some(json!({"domain": "site.orbit", "node": "a", "upstream": "http://127.0.0.1:8080"})),
        StatusCode::CONFLICT,
        "route.router_required",
    )
    .await;
    assert!(db::routes::by_domain("site.orbit").await.unwrap().is_none());

    web_project(&s).await;
    refuse(
        &s,
        Method::POST,
        "/api/v1/instances",
        Some(json!({"project": "shop", "node": "a", "name": "default", "domain": "shop.orbit"})),
        StatusCode::CONFLICT,
        "route.router_required",
    )
    .await;
}

static FAIL_PROBE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Nodes whose agent never answers again. Only `dead_routers_never_wedge_the_cluster` names its own nodes here.
static DEAD: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

fn router_agent() -> Application {
    use crate::bus::{Bus, fake::Agent};
    use orbit_proto::action;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    crate::app::testing_with(|state| {
        let fail_join = AtomicBool::new(true);
        let fail_detach = AtomicBool::new(true);
        let agent = Agent::new_with_node(move |node, kind, params| match kind {
            _ if DEAD.lock().unwrap().contains(&node) => Err(orbit_proto::ActionError::coded(
                "node.unreachable",
                "test Node is gone",
            )),
            action::VPN_CONVERGE
                if params["dns"]["records"]["detach.prod"] == "10.44.0.12"
                    && fail_detach.swap(false, Ordering::SeqCst) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "vpn.apply_failed",
                    "test refused DNS",
                ))
            }
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                "dns": {"digest": "a".repeat(64)}
            })),
            action::CLUSTER_ROUTER_PROBE => {
                let probes = params["probes"].as_array().unwrap();
                let probes_domain =
                    |domain: &str| probes.iter().any(|probe| probe["domain"] == domain);
                if (probes_domain("shop.prod") && FAIL_PROBE.swap(false, Ordering::SeqCst))
                    || (probes_domain("join.orbit") && fail_join.swap(false, Ordering::SeqCst))
                {
                    Err(orbit_proto::ActionError::coded(
                        "route.probe_failed",
                        "test refused TLS",
                    ))
                } else {
                    Ok(json!({}))
                }
            }
            action::INSTANCE_CREATE => Ok(json!({
                "container": "instance-1", "address": "10.253.0.30", "branch": "main",
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "seed": {"snapshot": "seed-0123456789abcdef0123456789abcdef01234567"},
                "conn": {"environment_id": "env-1", "version": "0.7.2"},
                "started": []
            })),
            action::INSTANCE_TRANSFER_EXPORT => {
                Ok(json!({"transfer": "t", "sha256": "a".repeat(64), "bytes": 1024}))
            }
            action::INSTANCE_TRANSFER_IMPORT => {
                Ok(json!({"container": "instance-1", "address": "10.253.1.20"}))
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

async fn web_project(s: &TestState) {
    let (status, reply) = call(s, Method::POST, "/api/v1/projects", Some(json!({
        "slug": "shop", "type": "laravel-app", "repository_url": "https://github.com/acme/shop.git",
        "root": "public", "default_branch": "main"
    }))).await;
    assert_eq!(status, StatusCode::CREATED, "{reply}");
}

#[laravel::test(app = router_agent)]
async fn an_active_router_tracks_private_routes_through_the_dev_instance_lifecycle(
    app: Application,
) {
    use orbit_proto::{action, cluster::Configure};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, wg, role) in [
        ("vpn", "10.44.0.1", "vpn"),
        ("router", "10.44.0.10", "ingress"),
        ("source", "10.44.0.11", "app-dev"),
        ("destination", "10.44.0.12", "app-dev"),
    ] {
        node(name, None).await;
        db::set_role(name, role, "active", now).await.unwrap();
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
    db::vpn::set_settings(
        &db::vpn::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        now,
    )
    .await
    .unwrap();
    let hub = router_operation(
        &s,
        Method::POST,
        "/api/v1/vpn/converge",
        None,
        "vpn.converge",
    )
    .await;
    assert_eq!(hub["status"], "succeeded", "{hub}");

    let id = create(&s, json!({"name": "Lab"})).await["id"]
        .as_i64()
        .unwrap();
    for member in ["router", "source", "destination"] {
        clusters::add_member(id, member, now).await.unwrap();
    }
    clusters::set_router(
        id,
        Some("router"),
        Some("active"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    web_project(&s).await;

    let read_config = |node: &str| {
        let run = agent
            .runs()
            .into_iter()
            .rev()
            .find(|r| r.node == node && r.kind == action::CLUSTER_CADDY_CONFIGURE)
            .unwrap_or_else(|| panic!("missing Cluster configuration for {node}"));
        serde_json::from_value::<Configure>(run.params)
            .unwrap()
            .config
    };
    let assert_router = |domain: &str, upstream: &str| {
        let proxies = read_config("router").unwrap().proxies;
        assert_eq!(proxies.len(), 1, "{proxies:?}");
        assert_eq!(proxies[0].domain, domain);
        assert_eq!(proxies[0].upstream, upstream);
    };
    let route = router_operation(
        &s,
        Method::POST,
        "/api/v1/instances",
        Some(
            json!({"project": "shop", "node": "source", "name": "default", "domain": "shop.orbit"}),
        ),
        "instance.create",
    )
    .await;
    assert_eq!(route["status"], "succeeded", "{route}");
    let instance = route["input"]["instance_id"].as_i64().unwrap();
    let domain = db::routes::for_instance(instance)
        .await
        .unwrap()
        .remove(0)
        .domain;
    assert_router(&domain, "10.44.0.11:443");
    assert_eq!(
        read_config("source").unwrap().member_sources,
        ["10.44.0.10"]
    );
    let dns = db::vpn::cluster_answers().await.unwrap().remove(0);
    assert_eq!(dns.names, std::slice::from_ref(&domain));
    assert_eq!(dns.router_address.to_string(), "10.44.0.10");

    let moved = router_operation(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{instance}/transfer"),
        Some(json!({"node": "destination"})),
        "instance.transfer",
    )
    .await;
    assert_eq!(moved["status"], "succeeded", "{moved}");
    assert_router(&domain, "10.44.0.12:443");
    assert!(read_config("source").is_none());
    assert_eq!(
        read_config("destination").unwrap().member_sources,
        ["10.44.0.10"]
    );

    let deleted = router_operation(
        &s,
        Method::DELETE,
        &format!("/api/v1/instances/{instance}"),
        None,
        "instance.destroy",
    )
    .await;
    assert_eq!(deleted["status"], "succeeded", "{deleted}");
    assert!(db::routes::by_domain(&domain).await.unwrap().is_none());
    assert!(read_config("router").unwrap().proxies.is_empty());
    assert!(read_config("destination").is_none());
    assert!(
        db::vpn::cluster_answers().await.unwrap()[0]
            .names
            .is_empty()
    );
}

async fn router_operation(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
    kind: &str,
) -> Value {
    let (status, reply) = call(s, method, path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["kind"], kind);
    crate::api::tests::finished(s, reply["data"]["id"].as_str().unwrap()).await
}

const ROUTER_MEMBER: &str = "/api/v1/clusters/1/nodes/router";
const FRESH_MEMBER: &str = "/api/v1/clusters/1/nodes/fresh";
const JOINING_MEMBER: &str = "/api/v1/clusters/1/nodes/joining";

async fn live_cluster(s: &TestState) {
    let now = Utc::now();
    for (name, wg, lan, role) in [
        ("vpn", "10.44.0.1", None, "vpn"),
        ("router", "10.44.0.10", Some("192.168.6.10"), "ingress"),
        ("existing", "10.44.0.11", Some("192.168.6.11"), "app-prod"),
        ("joining", "10.44.0.12", Some("192.168.6.12"), "app-prod"),
        ("fresh", "10.44.0.13", Some("192.168.6.13"), "app-prod"),
    ] {
        node(name, lan).await;
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::set_role(name, role, "active", now).await.unwrap();
        db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
            .await
            .unwrap();
        if name != "fresh" {
            crate::presence::test_seen(name, "0.1.0", now)
                .await
                .unwrap();
        }
    }
    assert_eq!(
        create(s, json!({"name": "Production", "tld": "prod"})).await["id"],
        1
    );
    for member in ["router", "existing"] {
        clusters::add_member(1, member, now).await.unwrap();
    }
    db::vpn::set_settings(
        &db::vpn::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        now,
    )
    .await
    .unwrap();
    let cert = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.key");
    crate::pki::import(cert, key, false).await.unwrap();
    for (method, url, kind) in [
        (Method::POST, "/api/v1/vpn/converge", "vpn.converge"),
        (
            Method::PUT,
            "/api/v1/clusters/1/router/router",
            "cluster.router_set",
        ),
    ] {
        let op = router_operation(s, method, url, None, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    private_route(s, "existing", "existing.prod").await;
    let op = router_operation(
        s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        "cluster.activate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
}

fn route_body(node: &str, domain: &str) -> Value {
    json!({"node": node, "domain": domain, "upstream": "http://127.0.0.1:8080"})
}

async fn private_route(s: &TestState, node: &str, domain: &str) {
    let op = router_operation(
        s,
        Method::POST,
        "/api/v1/routes",
        Some(route_body(node, domain)),
        "route.create",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["route"]["publication"], "private");
}

fn membership_steps(s: &TestState, before: usize) -> Vec<crate::bus::fake::Run> {
    use orbit_proto::action;
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .skip(before)
        .filter(|run| {
            matches!(
                run.kind.as_str(),
                action::PKI_RENEW
                    | action::CLUSTER_CADDY_CONFIGURE
                    | action::CLUSTER_ROUTER_PROBE
                    | action::VPN_CONVERGE
            )
        })
        .collect()
}

#[laravel::test(app = router_agent)]
async fn cluster_changes_membership_live_for_a_fresh_offline_node(app: Application) {
    use orbit_proto::action;

    let s = state(&app).await;
    live_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let initial = membership_steps(&s, 0)
        .into_iter()
        .rev()
        .find(|run| run.node == "router" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .unwrap()
        .params["config"]
        .clone();

    let force = json!({"force": true});
    refuse(
        &s,
        Method::DELETE,
        ROUTER_MEMBER,
        Some(force.clone()),
        StatusCode::CONFLICT,
        "cluster.router_detach_forbidden",
    )
    .await;
    crate::presence::test_seen(
        "router",
        "0.1.0",
        Utc::now() - chrono::TimeDelta::minutes(1),
    )
    .await
    .unwrap();
    refuse(
        &s,
        Method::PUT,
        FRESH_MEMBER,
        None,
        StatusCode::CONFLICT,
        "node.unreachable",
    )
    .await;
    refuse(
        &s,
        Method::DELETE,
        "/api/v1/clusters/1/nodes/existing",
        Some(force.clone()),
        StatusCode::CONFLICT,
        "node.unreachable",
    )
    .await;
    crate::presence::test_seen("router", "0.1.0", Utc::now())
        .await
        .unwrap();

    let before = agent.runs().len();
    let (status, reply) = keyed(&s, Method::PUT, FRESH_MEMBER, "join", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["kind"], "cluster.node_add");
    assert_eq!(reply["data"]["node"], "router");
    let id = reply["data"]["id"].as_str().unwrap();
    let added = crate::api::tests::finished(&s, id).await;
    assert_eq!(added["status"], "succeeded", "{added}");
    assert_eq!(
        added["result"],
        json!({"cluster_id": 1, "node": "fresh", "router": "router"})
    );
    let (status, replay) = keyed(&s, Method::PUT, FRESH_MEMBER, "join", None).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay["data"]["id"], id);
    let (status, conflict) = keyed(&s, Method::PUT, JOINING_MEMBER, "join", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(conflict["error"]["code"], "cluster.idempotency_conflict");
    let (status, cluster) = call(&s, Method::PUT, FRESH_MEMBER, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        cluster["data"]["nodes"],
        json!(["existing", "fresh", "router"])
    );

    let steps = membership_steps(&s, before);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[0].kind, action::CLUSTER_CADDY_CONFIGURE);
    assert_eq!(steps[0].params["config"]["proxies"], initial["proxies"]);
    assert!(
        steps[0].params["config"]["router_sources"]
            .as_array()
            .unwrap()
            .contains(&json!("192.168.6.13"))
    );
    assert_eq!(steps[1].kind, action::VPN_CONVERGE);
    assert_eq!(
        steps[1].params["dns"]["overrides"]["fresh"]["prod"],
        "192.168.6.10"
    );
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0].lan_members,
        ["existing", "fresh", "router"]
    );

    let before = agent.runs().len();
    let (status, reply) = keyed(
        &s,
        Method::DELETE,
        FRESH_MEMBER,
        "leave",
        Some(force.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    assert_eq!(reply["data"]["kind"], "cluster.node_remove");
    let id = reply["data"]["id"].as_str().unwrap();
    let removed = crate::api::tests::finished(&s, id).await;
    assert_eq!(removed["status"], "succeeded", "{removed}");
    let (status, replay) = keyed(&s, Method::DELETE, FRESH_MEMBER, "leave", Some(force)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay["data"]["id"], id);
    let steps = membership_steps(&s, before);
    assert_eq!(steps.len(), 2, "{steps:?}");
    assert_eq!(steps[0].params["config"], initial);
    assert_eq!(steps[1].params["dns"]["suffixes"]["prod"], "10.44.0.10");
    assert!(steps[1].params["dns"]["overrides"].get("fresh").is_none());
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert_eq!(cluster.nodes, ["existing", "router"]);
}

#[laravel::test(app = router_agent)]
async fn cluster_moves_live_private_routes_and_restores_the_router_on_probe_failure(
    app: Application,
) {
    use orbit_proto::action;

    let s = state(&app).await;
    live_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(action::ROUTE_CADDY_CONVERGE);
    let (status, pending) = call(
        &s,
        Method::POST,
        "/api/v1/routes",
        Some(route_body("joining", "join.orbit")),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{pending}");
    agent.wait_for_held_receipt().await;
    refuse(
        &s,
        Method::PUT,
        JOINING_MEMBER,
        None,
        StatusCode::CONFLICT,
        "cluster.router_busy",
    )
    .await;
    s.bus.release_held();
    let route = crate::api::tests::finished(&s, pending["data"]["id"].as_str().unwrap()).await;
    assert_eq!(route["status"], "succeeded", "{route}");
    // Settle the direct Route's VPN publication before measuring the membership orders.
    let vpn = router_operation(
        &s,
        Method::POST,
        "/api/v1/vpn/converge",
        None,
        "vpn.converge",
    )
    .await;
    assert_eq!(vpn["status"], "succeeded", "{vpn}");
    let before = agent.runs().len();
    let refused = router_operation(&s, Method::PUT, JOINING_MEMBER, None, "cluster.node_add").await;
    assert_eq!(refused["error_code"], "route.probe_failed", "{refused}");
    let steps = membership_steps(&s, before);
    assert_eq!(
        steps
            .iter()
            .map(|run| run.kind.as_str())
            .collect::<Vec<_>>(),
        [
            action::PKI_RENEW,
            action::CLUSTER_CADDY_CONFIGURE,
            action::CLUSTER_ROUTER_PROBE,
            action::CLUSTER_CADDY_CONFIGURE,
        ]
    );
    assert_eq!(steps[0].node, "joining");
    assert_eq!(
        steps[1].params["config"]["proxies"][1]["domain"],
        "join.orbit"
    );
    assert_eq!(
        steps[3].params["config"]["proxies"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        steps[3].params["config"]["proxies"][0]["domain"],
        "existing.prod"
    );
    assert_eq!(
        clusters::membership("joining")
            .await
            .unwrap()
            .unwrap()
            .cluster_id,
        None
    );
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0].names,
        ["existing.prod"]
    );

    let before = agent.runs().len();
    agent.hold_kind(action::CLUSTER_ROUTER_PROBE);
    let (status, accepted) = call(&s, Method::PUT, JOINING_MEMBER, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    agent.wait_for_held_receipt().await;
    for node in ["existing", "joining"] {
        refuse(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(route_body(node, "pending.orbit")),
            StatusCode::CONFLICT,
            "cluster.router_busy",
        )
        .await;
    }
    assert_eq!(
        clusters::membership("joining")
            .await
            .unwrap()
            .unwrap()
            .cluster_id,
        None
    );
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let steps = membership_steps(&s, before);
    assert_eq!(
        steps
            .iter()
            .map(|run| run.kind.as_str())
            .collect::<Vec<_>>(),
        [
            action::PKI_RENEW,
            action::CLUSTER_CADDY_CONFIGURE,
            action::CLUSTER_ROUTER_PROBE,
            action::VPN_CONVERGE,
            action::CLUSTER_CADDY_CONFIGURE,
        ]
    );
    assert_eq!(
        steps[3].params["dns"]["records"]["join.orbit"],
        "10.44.0.10"
    );
    assert_eq!(steps[4].node, "joining");
    assert_eq!(
        steps[4].params["config"]["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );

    private_route(&s, "joining", "detach.prod").await;
    let force = json!({"force": true});
    crate::presence::test_seen(
        "joining",
        "0.1.0",
        Utc::now() - chrono::TimeDelta::minutes(1),
    )
    .await
    .unwrap();
    refuse(
        &s,
        Method::DELETE,
        JOINING_MEMBER,
        Some(force.clone()),
        StatusCode::CONFLICT,
        "node.unreachable",
    )
    .await;
    crate::presence::test_seen("joining", "0.1.0", Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    let failed = router_operation(
        &s,
        Method::DELETE,
        JOINING_MEMBER,
        Some(force.clone()),
        "cluster.node_remove",
    )
    .await;
    assert_eq!(failed["error_code"], "vpn.apply_failed", "{failed}");
    let failed_steps = membership_steps(&s, before);
    assert_eq!(failed_steps.len(), 2);
    assert_eq!(failed_steps[0].node, "joining");
    assert_eq!(failed_steps[1].kind, action::VPN_CONVERGE);
    assert!(
        clusters::get(1)
            .await
            .unwrap()
            .unwrap()
            .nodes
            .contains(&"joining".into())
    );
    assert!(
        db::vpn::cluster_answers().await.unwrap()[0]
            .names
            .contains(&"detach.prod".into())
    );

    let before = agent.runs().len();
    let op = router_operation(
        &s,
        Method::DELETE,
        JOINING_MEMBER,
        Some(force),
        "cluster.node_remove",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let steps = membership_steps(&s, before);
    assert_eq!(
        steps
            .iter()
            .map(|run| (run.node.as_str(), run.kind.as_str()))
            .collect::<Vec<_>>(),
        [
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("vpn", action::VPN_CONVERGE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    assert!(steps[0].params["config"].is_null());
    let dns = &steps[1].params["dns"];
    assert_eq!(dns["records"]["join.orbit"], "10.44.0.12");
    assert_eq!(dns["records"]["detach.prod"], "10.44.0.12");
    assert_eq!(dns["suffixes"]["prod"], "10.44.0.10");
    assert!(dns["overrides"].get("joining").is_none());
    let config = &steps[2].params["config"];
    assert_eq!(config["proxies"].as_array().unwrap().len(), 1);
    assert_eq!(config["proxies"][0]["domain"], "existing.prod");
    assert!(
        !config["router_sources"]
            .as_array()
            .unwrap()
            .contains(&json!("192.168.6.12"))
    );
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert_eq!(cluster.nodes, ["existing", "router"]);
}

#[laravel::test(app = router_agent)]
async fn router_moves_only_after_the_candidate_probes_and_the_hub_accepts_dns(app: Application) {
    use orbit_proto::{action, cluster::Configure, pki::NodePki};
    use std::sync::atomic::Ordering;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, wg, lan) in [
        ("vpn", "10.44.0.1", None),
        ("a", "10.44.0.10", Some("192.168.6.10")),
        ("b", "10.44.0.11", Some("192.168.6.11")),
        ("member", "10.44.0.12", Some("192.168.6.12")),
    ] {
        node(name, lan).await;
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
    db::set_role("vpn", "vpn", "active", now).await.unwrap();
    db::vpn::set_settings(
        &db::vpn::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        now,
    )
    .await
    .unwrap();
    let hub = router_operation(
        &s,
        Method::POST,
        "/api/v1/vpn/converge",
        None,
        "vpn.converge",
    )
    .await;
    assert_eq!(hub["status"], "succeeded", "{hub}");
    let cert = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.key");
    crate::pki::import(cert, key, false).await.unwrap();
    let cluster = create(&s, json!({"name": "Production", "tld": "prod"})).await;
    assert_eq!(cluster["id"], 1);
    for name in ["a", "b", "member"] {
        let (status, reply) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/clusters/1/nodes/{name}"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    for (domain, name) in [("a-site.prod", "a"), ("shop.prod", "member")] {
        db::set_role(name, "app-prod", "active", now).await.unwrap();
        let route = router_operation(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({
                "domain": domain, "node": name, "upstream": "http://127.0.0.1:8080"
            })),
            "route.create",
        )
        .await;
        assert_eq!(route["status"], "succeeded", "{route}");
        assert_eq!(route["result"]["route"]["publication"], "private");
    }

    let a = "/api/v1/clusters/1/router/a";
    let b = "/api/v1/clusters/1/router/b";
    let unset = "/api/v1/clusters/1/router";
    let result = router_operation(&s, Method::PUT, a, None, "cluster.router_set").await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let (status, skipped) = keyed(&s, Method::PUT, a, "same-router", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(skipped["meta"]["skipped"], "cluster.router_unchanged");
    assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    let result = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        "cluster.activate",
    )
    .await;
    assert_eq!(result["status"], "succeeded", "{result}");
    refuse(
        &s,
        Method::DELETE,
        unset,
        Some(json!({"force": true})),
        StatusCode::CONFLICT,
        "cluster.active_router_required",
    )
    .await;

    FAIL_PROBE.store(true, Ordering::SeqCst);
    let before = agent.runs().len();
    let refused = router_operation(&s, Method::PUT, b, None, "cluster.router_set").await;
    assert_eq!(refused["error_code"], "route.probe_failed", "{refused}");
    assert_eq!(
        clusters::get(1).await.unwrap().unwrap().router.as_deref(),
        Some("a")
    );
    assert!(
        agent.runs()[before..]
            .iter()
            .all(|run| run.kind != action::VPN_CONVERGE)
    );
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0]
            .router_address
            .to_string(),
        "10.44.0.10"
    );

    let before = agent.runs().len();
    let result = router_operation(&s, Method::PUT, b, None, "cluster.router_set").await;
    assert_eq!(result["status"], "succeeded", "{result}");
    let runs = agent.runs();
    let steps = &runs[before..];
    let steps: Vec<_> = steps
        .iter()
        .filter(|run| {
            !matches!(
                run.kind.as_str(),
                action::PKI_RENEW | action::NODE_WIREGUARD_CONVERGE
            )
        })
        .collect();
    assert_eq!(
        steps
            .iter()
            .map(|run| (run.node.as_str(), run.kind.as_str()))
            .collect::<Vec<_>>(),
        [
            ("b", action::CLUSTER_ROUTER_PREPARE),
            ("member", action::CLUSTER_CADDY_CONFIGURE),
            ("b", action::CLUSTER_CADDY_CONFIGURE),
            ("b", action::CLUSTER_ROUTER_PROBE),
            ("vpn", action::VPN_CONVERGE),
            ("member", action::CLUSTER_CADDY_CONFIGURE),
            ("a", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    let pki: NodePki = serde_json::from_value(steps[0].params["pki"].clone()).unwrap();
    assert_eq!(
        ::pem::parse(&pki.root).unwrap().contents(),
        ::pem::parse(cert).unwrap().contents()
    );
    assert!(pki.key.starts_with("-----BEGIN PRIVATE KEY-----"));
    let scope: Configure = serde_json::from_value(steps[1].params.clone()).unwrap();
    assert_eq!(
        scope.config.unwrap().member_sources,
        ["10.44.0.10", "10.44.0.11", "192.168.6.10", "192.168.6.11"]
    );
    let router: Configure = serde_json::from_value(steps[2].params.clone()).unwrap();
    let sites = router.config.unwrap().proxies;
    assert!(sites.iter().all(|site| !site.domain.contains(".old.")));
    assert!(
        sites
            .iter()
            .any(|site| site.domain == "shop.prod" && site.upstream == "192.168.6.12:443")
    );
    assert_eq!(steps[4].params["dns"]["suffixes"]["prod"], "10.44.0.11");
    assert_eq!(
        steps[4].params["dns"]["overrides"]["member"]["prod"],
        "192.168.6.11"
    );
    assert_eq!(
        steps[5].params["config"]["member_sources"],
        json!(["10.44.0.11", "192.168.6.11"])
    );
    assert_eq!(steps[6].params["config"]["proxies"], json!([]));
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.router.as_deref(), Some("b"));
    assert!(cluster.retiring_router.is_none());
    let (status, replay) = keyed(&s, Method::PUT, a, "same-router", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(replay, skipped);
    assert_eq!(
        clusters::get(1).await.unwrap().unwrap().router.as_deref(),
        Some("b")
    );
    let route = db::routes::by_domain("shop.prod").await.unwrap().unwrap();
    db::set_role("member", "app-dev", "active", now)
        .await
        .unwrap();
    let route_path = format!("/api/v1/routes/{}", route.id);
    let updated = router_operation(
        &s,
        Method::PATCH,
        &route_path,
        Some(json!({"domain": "renamed.prod"})),
        "route.update",
    )
    .await;
    assert_eq!(updated["status"], "succeeded", "{updated}");
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0].names,
        ["a-site.prod", "renamed.prod"]
    );
    let deleted = router_operation(&s, Method::DELETE, &route_path, None, "route.destroy").await;
    assert_eq!(deleted["status"], "succeeded", "{deleted}");
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0].names,
        ["a-site.prod"]
    );

    let result = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        None,
        "cluster.deactivate",
    )
    .await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    refuse(
        &s,
        Method::DELETE,
        unset,
        None,
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    let result = router_operation(
        &s,
        Method::DELETE,
        unset,
        Some(json!({"force": true})),
        "cluster.router_unset",
    )
    .await;
    assert_eq!(result["status"], "succeeded", "{result}");
    assert!(clusters::get(1).await.unwrap().unwrap().router.is_none());
    assert_eq!(
        call(&s, Method::DELETE, unset, Some(json!({"force": true})))
            .await
            .1["meta"]["skipped"],
        "cluster.router_unchanged"
    );
    assert!(agent.wire_orders().iter().all(|wire| {
        !serde_json::to_string(&wire.order)
            .unwrap()
            .contains("PRIVATE KEY")
    }));
    crate::api::tests::assert_operations_hold_none_of(&["PRIVATE KEY"]).await;
}

#[laravel::test(app = router_agent)]
async fn dead_routers_never_wedge_the_cluster(app: Application) {
    use crate::db::clusters::State;

    let s = state(&app).await;
    let now = Utc::now();
    for (name, wg, lan) in [
        ("vpn", "10.44.0.1", None),
        ("doomed", "10.44.0.20", Some("192.168.6.20")),
        ("spare", "10.44.0.21", Some("192.168.6.21")),
        ("host", "10.44.0.22", Some("192.168.6.22")),
    ] {
        node(name, lan).await;
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::record_seal_key(name, &s.bus.agent().unwrap().seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
    }
    db::set_role("vpn", "vpn", "active", now).await.unwrap();
    db::vpn::set_settings(
        &db::vpn::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: Some("vpn".into()),
            imported_domains: vec![],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        },
        now,
    )
    .await
    .unwrap();
    let cert = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../gateway-core/src/pki_fixtures/throwaway-root.key");
    crate::pki::import(cert, key, false).await.unwrap();
    create(&s, json!({"name": "Production", "tld": "prod"})).await;
    for member in ["doomed", "spare", "host"] {
        clusters::add_member(1, member, now).await.unwrap();
    }
    for (method, url, kind) in [
        (Method::POST, "/api/v1/vpn/converge", "vpn.converge"),
        (
            Method::PUT,
            "/api/v1/clusters/1/router/doomed",
            "cluster.router_set",
        ),
    ] {
        let op = router_operation(&s, method, url, None, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    db::set_role("host", "app-prod", "active", now)
        .await
        .unwrap();
    private_route(&s, "host", "store.prod").await;
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        "cluster.activate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");

    // The Router dies for good. Replacing it finishes once DNS and the member point at the new Router.
    DEAD.lock().unwrap().push("doomed");
    let op = router_operation(
        &s,
        Method::PUT,
        "/api/v1/clusters/1/router/spare",
        None,
        "cluster.router_set",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["withdrawn"]["node"], "doomed");
    assert_eq!(
        op["result"]["withdrawn"]["error"],
        "node.unreachable: test Node is gone"
    );
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.router.as_deref(), Some("spare"));
    assert_eq!(cluster.router_status.as_deref(), Some("active"));
    assert!(cluster.retiring_router.is_none());

    // The new Router dies too and goes offline: deactivation still withdraws DNS and opens the member.
    DEAD.lock().unwrap().push("spare");
    crate::presence::test_seen("spare", "0.1.0", now - chrono::TimeDelta::hours(1))
        .await
        .unwrap();
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        None,
        "cluster.deactivate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["withdrawn"]["node"], "spare");
    assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.state, State::Inactive);
    assert_eq!(cluster.router_status.as_deref(), Some("active"));

    // A Cluster left between two dead Routers recovers only through a forced unset.
    let unset = "/api/v1/clusters/1/router";
    for status in ["activating", "deactivating"] {
        clusters::set_router(
            1,
            Some("spare"),
            Some(status),
            (status == "activating").then_some("doomed"),
            State::Active,
            now,
        )
        .await
        .unwrap();
        if status == "activating" {
            refuse(
                &s,
                Method::POST,
                "/api/v1/clusters/1/deactivate",
                None,
                StatusCode::CONFLICT,
                "cluster.router_transition_conflict",
            )
            .await;
        }
        let op = router_operation(
            &s,
            Method::DELETE,
            unset,
            Some(json!({"force": true})),
            "cluster.router_unset",
        )
        .await;
        assert_eq!(op["status"], "succeeded", "{status}: {op}");
        let cluster = clusters::get(1).await.unwrap().unwrap();
        assert!(cluster.router.is_none(), "{status}");
        assert!(cluster.router_status.is_none(), "{status}");
        assert!(cluster.retiring_router.is_none(), "{status}");
        assert_eq!(cluster.state, State::Inactive, "{status}");
        assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    }
}
