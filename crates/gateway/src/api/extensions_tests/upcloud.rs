//! Exercise the real HTTP and MCP gates, SQLite, host RPC and provider HTTP adapter on loopback.
use super::*;
use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::get};
use chrono::Utc;
use orbit_gateway_core::upcloud_client::with_test_server;
use tokio::net::TcpListener;

use crate::{bus, db, extensions, presence};

const ROOT: &str = "/api/v1/upcloud";
const NODE: &str = "/api/v1/upcloud/firewalls/edge";
const PREVIEW: &str = "/api/v1/upcloud/firewalls/edge/preview";
const UUID: &str = "0414e0d7-4436-4037-9dd8-6eaf47dce599";
const TOKEN: &str = "synthetic-sensitive-value";

#[laravel::test(app = crate::app::testing_mcp)]
async fn gateway_only_switch_credentials_and_redaction(app: Application) {
    let s = state(&app).await;
    assert!(
        !tool_names(&s)
            .await
            .iter()
            .any(|name| name.starts_with("upcloud-"))
    );
    assert_eq!(
        code(&call(&s, Method::GET, ROOT, None).await.1),
        "extension.disabled"
    );
    assert_eq!(
        code(&tool(&s, "upcloud-settings", json!({})).await.0),
        "extension.disabled"
    );
    assert_eq!(switch(&s, "upcloud", "enable").await.0, StatusCode::OK);
    let list = mcp(&s, "tools/list", json!({})).await;
    let schema = &list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "upcloud-configure")
        .unwrap()["inputSchema"];
    assert_eq!(schema["properties"]["token"]["writeOnly"], true);
    db::access::insert_operator_node("phone", "10.44.0.40", "linux", Utc::now())
        .await
        .unwrap();
    for (method, path) in [
        (Method::PUT, ROOT),
        (Method::GET, NODE),
        (Method::POST, PREVIEW),
        (Method::DELETE, NODE),
    ] {
        let res = app.request(method, path).with_ip([10, 44, 0, 40]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
    }
    let initial = tool(&s, "upcloud-settings", json!({})).await.0;
    assert_eq!(initial["data"]["manage_firewalls"], false);
    assert_eq!(initial["data"]["configured"], false);
    let (bad, error) = tool(&s, "upcloud-configure", json!({"token":[TOKEN]})).await;
    assert!(error && !bad.to_string().contains(TOKEN));
    let (saved, error) = tool(&s, "upcloud-configure", json!({"token":TOKEN})).await;
    assert!(!error && !saved.to_string().contains(TOKEN));
    assert_eq!(saved["data"]["connection"], "unverified");
    assert_eq!(saved["data"]["manage_firewalls"], false);
    let ciphertext = db::sql("SELECT token FROM upcloud_settings")
        .unwrap()
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    assert!(!ciphertext.contains(TOKEN));
    for activity in db::activities::list(
        &db::activities::Filter {
            command: Some("upcloud:configure"),
            ..Default::default()
        },
        10,
    )
    .await
    .unwrap()
    {
        assert!(!json!(activity).to_string().contains(TOKEN));
    }
    assert_eq!(switch(&s, "upcloud", "disable").await.0, StatusCode::OK);
    assert_eq!(switch(&s, "upcloud", "enable").await.0, StatusCode::OK);
    assert_eq!(call(&s, Method::GET, ROOT, None).await.1, saved);
}

#[derive(Clone, Default)]
struct Live(Arc<Mutex<Vec<Value>>>);

fn fixture() -> Application {
    let rules = Live::default();
    let live = rules.clone();
    let builder = crate::app::testing_builder(move |state| {
        let live = live.clone();
        let agent = bus::fake::Agent::new(move |kind, _| {
            assert_eq!(kind, orbit_proto::rpc::kind::FIREWALL_LIST);
            let rules = live.0.lock().unwrap();
            Ok(json!({"table":"orbit_firewall","present":true,"in_sync":true,"rules":[],"live":*rules}))
        });
        state.bus = Arc::new(bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .with_services(move |services| { services.instance(rules.clone()); });
    crate::app::testing_mcp_from(builder)
}

async fn seed(s: &TestState) {
    let now = Utc::now();
    db::insert_node("edge", "192.0.2.3", &["ingress".into()], now)
        .await
        .unwrap();
    db::set_role("edge", "ingress", "active", now)
        .await
        .unwrap();
    let seal = s.bus.agent().unwrap().seal_key("edge");
    db::record_seal_key("edge", &seal).await.unwrap();
    presence::test_seen("edge", "0.1.0", now).await.unwrap();
    s.node_states.record(
        serde_json::from_value(json!({
            "node":"edge","observed_at":now,"settings":"s","tools":{},
            "roles":{"ingress":{"planned":"abc","applied":"abc","drift":[]}},
            "role_settings":orbit_proto::RoleSettings::default().digest(),
            "firewall":{"mode":"coexist","detected_mode":"coexist","in_sync":true}
        }))
        .unwrap(),
        now,
    );
    switch(s, "upcloud", "enable").await;
    let (status, result) = call(s, Method::PUT, ROOT, Some(json!({"token":TOKEN}))).await;
    assert_eq!(status, StatusCode::OK, "{result}");
}

fn profile() -> Value {
    json!({"uuid":UUID,"public_ip":"192.0.2.3","mode":"coexist","ssh_via_tunnel":true,
        "udp_returns":[{"source":"203.0.113.53","source_port":53,"local_start":40000,"local_end":60999}],
        "web":{"http":80,"https":443,"quic":false}})
}

struct Remote {
    server: Value,
    rules: Vec<Value>,
    writes: Vec<&'static str>,
    reject: bool,
    ignore: bool,
}
type Shared = Arc<Mutex<Remote>>;

async fn get_rules(State(remote): State<Shared>) -> Json<Value> {
    let mut rules = remote.lock().unwrap().rules.clone();
    for (i, r) in rules.iter_mut().enumerate() {
        r["position"] = json!((i + 1).to_string());
        for key in [
            "family",
            "protocol",
            "comment",
            "icmp_type",
            "source_address_start",
            "source_address_end",
            "source_port_start",
            "source_port_end",
            "destination_address_start",
            "destination_address_end",
            "destination_port_start",
            "destination_port_end",
        ] {
            if r[key].is_null() {
                r[key] = json!("");
            }
        }
    }
    Json(json!({"firewall_rules":{"firewall_rule":rules}}))
}

async fn put_rules(State(remote): State<Shared>, Json(body): Json<Value>) -> StatusCode {
    let mut r = remote.lock().unwrap();
    r.writes.push("rules");
    if r.reject {
        return StatusCode::FORBIDDEN;
    }
    if !r.ignore {
        r.rules = body["firewall_rules"]["firewall_rule"]
            .as_array()
            .unwrap()
            .clone();
    }
    StatusCode::NO_CONTENT
}

fn simulator(remote: Shared) -> Router {
    let path = format!("/1.3/server/{UUID}");
    Router::new()
        .route(
            &path,
            get(|State(remote): State<Shared>| async move {
                Json(json!({"server":remote.lock().unwrap().server}))
            })
            .put(
                |State(remote): State<Shared>, Json(body): Json<Value>| async move {
                    let mut r = remote.lock().unwrap();
                    r.writes.push("switch");
                    assert_eq!(body["server"]["firewall"], "on");
                    assert_eq!(r.rules.last().unwrap()["action"], "accept");
                    r.server
                        .as_object_mut()
                        .unwrap()
                        .extend(body["server"].as_object().unwrap().clone());
                    (StatusCode::ACCEPTED, Json(json!({"server":r.server})))
                },
            ),
        )
        .route(
            &format!("{path}/firewall_rule"),
            get(get_rules).put(put_rules),
        )
        .with_state(remote)
}

async fn tick() {
    let work = &extensions::registry()
        .find("upcloud")
        .unwrap()
        .scheduled_work()[0];
    extensions::schedule::tick("upcloud", work).await.unwrap();
}

async fn preview(s: &TestState) -> Value {
    let (status, reply) = call(s, Method::POST, PREVIEW, Some(profile())).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(!reply.to_string().contains(TOKEN));
    reply["data"].clone()
}

async fn select(s: &TestState, preview: &Value, adopt: bool) -> Value {
    let body = json!({"preview_id":preview["preview_id"],"adopt":adopt});
    call(s, Method::PUT, NODE, Some(body)).await.1
}

#[laravel::test(app = fixture)]
async fn adoption_staging_drift_recovery_and_opt_out(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    let inventory = json!({"interfaces":{"interface":[
        {"type":"public","ip_addresses":{"ip_address":[{"address":"192.0.2.3","family":"IPv4"},{"address":"2001:db8::1","family":"IPv6"}]}},
        {"type":"utility","ip_addresses":{"ip_address":[{"address":"10.12.0.4","family":"IPv4"}]}}
    ]}});
    let remote = Arc::new(Mutex::new(Remote {
        server: json!({"uuid":UUID,"networking":inventory,"firewall":"off","firewall_public_default_incoming_action":"accept","firewall_public_default_outgoing_action":"accept","password":TOKEN}),
        rules: vec![json!({"direction":"in","action":"accept","comment":TOKEN})],
        writes: vec![],
        reject: false,
        ignore: false,
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::select! {
        result=axum::serve(listener,simulator(remote.clone())).into_future()=>panic!("simulator stopped: {result:?}"),
        ()=with_test_server(addr, exercise(&s,&remote))=>{}
    }
}

async fn report_peer(s: &TestState) {
    let input = orbit_gateway_nodes::vpn::bootstrap_peer_input("edge")
        .await
        .unwrap()
        .unwrap();
    let mut observed = s.node_states.fresh("edge", Utc::now()).unwrap();
    observed.wireguard_peer = Some(orbit_proto::state::WireGuardPeerState {
        input_digest: orbit_proto::state::wireguard_peer_input_digest(&input).unwrap(),
        public_key: db::get_node("edge")
            .await
            .unwrap()
            .unwrap()
            .wireguard_public_key
            .unwrap(),
    });
    s.node_states.record(observed, Utc::now());
}

async fn seed_vpn(s: &TestState) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let now = Utc::now();
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(profile())).await.1),
        "upcloud.vpn"
    );
    db::insert_node("hub", "198.51.100.5", &[], now)
        .await
        .unwrap();
    db::set_role("hub", "vpn", "active", now).await.unwrap();
    for (node, ip, byte) in [("hub", "10.44.0.1", 1), ("edge", "10.44.0.3", 2)] {
        db::vpn::set_wireguard_ip(node, Some(ip.parse().unwrap()))
            .await
            .unwrap();
        db::node_settings::set_wireguard_key(node, &STANDARD.encode([byte; 32]))
            .await
            .unwrap();
    }
    let mut vpn = db::vpn::Settings {
        address: "10.44.0.1/24".into(),
        listen_port: 51820,
        endpoint: None,
        domain: "orbit".into(),
        hub_node: Some("hub".into()),
        imported_domains: vec![],
        zone_digest: None,
        applied_input: None,
        peer_policy: None,
        converged_at: None,
    };
    db::vpn::set_settings(&vpn, now).await.unwrap();
    db::vpn::set_converged(&"a".repeat(64), "input", now)
        .await
        .unwrap();
    report_peer(s).await;
    // The unset endpoint follows the numeric hub host and the configured port.
    assert_transport(&preview(s).await);
    for value in [
        "vpn.example.test:51820",
        "198.51.100.5:51999",
        "10.0.0.4:51820",
        "198.51.100.6:51820",
    ] {
        vpn.endpoint = Some(value.into());
        db::vpn::set_settings(&vpn, now).await.unwrap();
        assert_eq!(
            code(&call(s, Method::POST, PREVIEW, Some(profile())).await.1),
            "upcloud.vpn"
        );
    }
    vpn.endpoint = Some("198.51.100.5:51820".into());
    vpn.hub_node = Some("wrong".into());
    db::vpn::set_settings(&vpn, now).await.unwrap();
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(profile())).await.1),
        "upcloud.vpn"
    );
    vpn.hub_node = Some("hub".into());
    db::vpn::set_settings(&vpn, now).await.unwrap();
}

async fn transition(s: &TestState, remote: &Shared) {
    operator(s, "deny", "udp", "31988:42000", "any").await;
    tick().await;
    let endpoint = "[2001:db8::5]:51821";
    let patch = json!({"endpoint":endpoint,"listen_port":51821});
    let (_, response) = call(s, Method::PATCH, "/api/v1/vpn", Some(patch)).await;
    assert_eq!(code(&response), "upcloud.transition", "{response}");
    let mut vpn = db::vpn::settings().await.unwrap().unwrap();
    assert_eq!(vpn.listen_port, 51820);
    let writes = {
        let mut r = remote.lock().unwrap();
        let deny = r
            .rules
            .iter()
            .position(|v| v["action"] == "drop" && v["destination_port_start"] == "31988")
            .unwrap();
        for (ip, port) in [("198.51.100.5", "51820"), ("2001:db8::5", "51821")] {
            for local in [31988, 41112] {
                assert!(
                    r.rules[..deny]
                        .iter()
                        .any(|v| v["source_address_start"] == ip
                            && v["source_address_end"] == ip
                            && v["source_port_start"] == port
                            && v["protocol"] == "udp"
                            && v["action"] == "accept"
                            && (v["destination_port_start"].is_null()
                                || v["destination_port_start"] == local.to_string()))
                );
            }
        }
        // Equivalent representation of the current directional defaults.
        let count = r.rules.len();
        r.rules.truncate(count - 2);
        for rule in &mut r.rules {
            if rule["source_address_start"] == "2001:db8::5" {
                rule["source_address_start"] = json!("2001:0DB8:0000:0000:0000:0000:0000:0005");
            }
        }
        r.writes.len()
    };
    db::sql("UPDATE upcloud_firewalls SET staged_at=unixepoch()-130,submitted_at=unixepoch()-125")
        .unwrap()
        .statement()
        .await
        .unwrap();
    extensions::registry()
        .find("upcloud")
        .unwrap()
        .prepare_vpn_endpoint(Some(endpoint), 51821)
        .await
        .unwrap();
    assert_eq!(remote.lock().unwrap().writes.len(), writes);
    vpn.listen_port = 51821;
    vpn.endpoint = Some(endpoint.into());
    db::vpn::set_settings(&vpn, Utc::now()).await.unwrap();
    tick().await;
    assert_eq!(remote.lock().unwrap().writes.len(), writes);
    report_peer(s).await;
    tick().await;
    let r = remote.lock().unwrap();
    assert_eq!(r.writes.len(), writes + 1);
    assert!(
        !r.rules
            .iter()
            .any(|v| v["source_address_start"] == "198.51.100.5")
    );
    assert!(
        r.rules
            .iter()
            .any(|v| v["source_address_start"] == "2001:db8::5")
    );
}

async fn exercise(s: &TestState, remote: &Shared) {
    let serving = format!(
        "{ROOT}/firewalls/{}/preview",
        crate::api::tests::SERVING_NODE
    );
    assert_eq!(
        code(&call(s, Method::POST, &serving, Some(profile())).await.1),
        "upcloud.unsupported"
    );
    for role in ["vpn", "gateway"] {
        db::set_role("edge", role, "active", Utc::now())
            .await
            .unwrap();
        assert_eq!(
            code(&call(s, Method::POST, PREVIEW, Some(profile())).await.1),
            "upcloud.unsupported"
        );
        db::delete_role("edge", role).await.unwrap();
    }
    seed_vpn(s).await;
    for field in [
        "firewall_public_default_incoming_action",
        "firewall_public_default_outgoing_action",
    ] {
        let saved = remote
            .lock()
            .unwrap()
            .server
            .as_object_mut()
            .unwrap()
            .remove(field)
            .unwrap();
        assert_eq!(
            code(&call(s, Method::POST, PREVIEW, Some(profile())).await.1),
            "upcloud.provider"
        );
        remote.lock().unwrap().server[field] = saved;
    }
    let mut invalid = profile();
    invalid["wireguard"] = json!({"local_port":31988});
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(invalid)).await.1),
        "validation.failed"
    );
    let mut invalid = profile();
    invalid["mode"] = json!("enforce");
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(invalid)).await.1),
        "upcloud.host"
    );
    let mut invalid = profile();
    invalid["public_ip"] = json!("192.0.2.4");
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(invalid)).await.1),
        "upcloud.identity"
    );
    let mut oversized = profile();
    oversized["udp_returns"] = json!(vec![oversized["udp_returns"][0].clone(); 1000]);
    assert_eq!(
        code(&call(s, Method::POST, PREVIEW, Some(oversized)).await.1),
        "upcloud.unsafe"
    );
    let review = preview(s).await;
    assert_eq!(review["adoption_required"], true);
    assert_transport(&review);
    assert_eq!(code(&select(s, &review, true).await), "upcloud.paused");
    let settings = json!({"manage_firewalls":true});
    call(s, Method::PUT, ROOT, Some(settings.clone())).await;
    tick().await;
    assert_eq!(
        code(&select(s, &review, false).await),
        "upcloud.adoption_required"
    );
    remote.lock().unwrap().rules[0]["action"] = json!("drop");
    assert_eq!(code(&select(s, &review, true).await), "upcloud.stale");
    assert!(remote.lock().unwrap().writes.is_empty());
    let review = preview(s).await;
    remote.lock().unwrap().ignore = true;
    let failed = select(s, &review, true).await;
    assert_eq!(code(&failed), "upcloud.staging");
    assert_eq!(failed["error"]["details"]["selection_recorded"], true);
    assert_eq!(remote.lock().unwrap().writes, ["rules"]);
    remote.lock().unwrap().ignore = false;
    tick().await;
    assert_eq!(remote.lock().unwrap().writes, ["rules", "rules", "switch"]);
    tick().await;
    let show = call(s, Method::GET, NODE, None).await.1;
    assert!(!show.to_string().contains(TOKEN));
    assert_eq!(
        show["data"]["selection"]["status"], "configuration_matches",
        "{show}"
    );
    assert_eq!(remote.lock().unwrap().writes.len(), 3);
    assert_eq!(code(&select(s, &review, true).await), "upcloud.stale");
    remote.lock().unwrap().rules.clear();
    for role in ["vpn", "gateway"] {
        db::set_role("edge", role, "active", Utc::now())
            .await
            .unwrap();
        tick().await;
        let show = call(s, Method::GET, NODE, None).await.1;
        assert_eq!(
            show["data"]["selection"]["last_error"],
            "upcloud.unsupported"
        );
        db::delete_role("edge", role).await.unwrap();
    }
    let field = "firewall_public_default_incoming_action";
    remote
        .lock()
        .unwrap()
        .server
        .as_object_mut()
        .unwrap()
        .remove(field);
    tick().await;
    assert_eq!(
        call(s, Method::GET, NODE, None).await.1["data"]["selection"]["last_error"],
        "upcloud.provider"
    );
    remote.lock().unwrap().server[field] = json!("drop");
    assert_eq!(remote.lock().unwrap().writes.len(), 3);
    remote.lock().unwrap().reject = true;
    tick().await;
    tick().await;
    let show = call(s, Method::GET, NODE, None).await.1;
    assert_eq!(show["data"]["selection"]["last_error"], "upcloud.provider");
    assert_eq!(show["data"]["changes"][0]["attempts"], 2);
    remote.lock().unwrap().reject = false;
    // Race the same two paths as an operator change and a scheduled repair.
    let extension = extensions::registry().find("upcloud").unwrap();
    let (result, ()) = tokio::join!(extension.firewall_changed("edge"), tick());
    result.unwrap();
    assert_eq!(remote.lock().unwrap().writes.len(), 6);
    assert_eq!(
        json!(remote.lock().unwrap().rules),
        review["desired"]["rules"]
    );
    call(s, Method::DELETE, NODE, None).await;
    tick().await;
    assert_eq!(remote.lock().unwrap().writes.len(), 6);
    assert_eq!(
        call(s, Method::GET, NODE, None).await.1["data"]["selected"],
        false
    );
    let review = preview(s).await;
    assert_eq!(select(s, &review, true).await["data"]["selected"], true);
    let id = operator(s, "allow", "tcp", "8001", "192.0.2.5").await;
    tick().await;
    let show = call(s, Method::GET, NODE, None).await.1;
    assert_eq!(show["data"]["selection"]["pending_allow_ids"], json!([id]));
    assert!(
        !remote
            .lock()
            .unwrap()
            .rules
            .iter()
            .any(|r| r["destination_port_start"] == "8001")
    );
    let writes = remote.lock().unwrap().writes.len();
    switch(s, "upcloud", "disable").await;
    remote.lock().unwrap().rules.clear();
    switch(s, "upcloud", "enable").await;
    call(s, Method::PUT, ROOT, Some(settings)).await;
    tick().await;
    assert_eq!(remote.lock().unwrap().writes.len(), writes);
    exercise_enforce(s, remote).await;
}

async fn exercise_enforce(s: &TestState, remote: &Shared) {
    {
        let mut r = remote.lock().unwrap();
        r.server["firewall"] = json!("off");
        r.server["firewall_public_default_incoming_action"] = json!("drop");
        r.writes.clear();
    }
    let mut observed = s.node_states.fresh("edge", Utc::now()).unwrap();
    let firewall = observed.firewall.as_mut().unwrap();
    firewall.mode = orbit_proto::firewall::PolicyMode::Enforce;
    firewall.detected_mode = Some(firewall.mode);
    s.node_states.record(observed, Utc::now());
    let mut input = profile();
    input["mode"] = json!("enforce");
    input.as_object_mut().unwrap().remove("web");
    let review = call(s, Method::POST, PREVIEW, Some(input.clone())).await.1;
    assert_eq!(review["data"]["adoption_required"], false, "{review}");
    let selected = select(s, &review["data"], false).await;
    assert_eq!(
        selected["data"]["selection"]["status"], "submitted",
        "{selected}"
    );
    assert!(
        remote
            .lock()
            .unwrap()
            .rules
            .iter()
            .any(|r| r["protocol"] == "udp" && r["destination_port_start"] == "443")
    );
    // A GET returns decimal string positions and every unset match as "".
    // The directional defaults are server fields, never synthetic chain entries.
    tick().await;
    tick().await;
    assert_eq!(
        call(s, Method::GET, NODE, None).await.1["data"]["selection"]["status"],
        "configuration_matches"
    );
    assert_eq!(remote.lock().unwrap().writes, ["rules", "switch"]);
    exercise_rules(s, remote, input).await;
    transition(s, remote).await;
    let writes = remote.lock().unwrap().writes.len();
    call(
        s,
        Method::PUT,
        ROOT,
        Some(json!({"manage_firewalls":false})),
    )
    .await;
    tick().await;
    assert_eq!(remote.lock().unwrap().writes.len(), writes);
    assert_eq!(
        call(s, Method::GET, NODE, None).await.1["data"]["selected"],
        false
    );
}

fn assert_transport(review: &Value) {
    let rules = review["desired"]["rules"].as_array().unwrap();
    for family in ["IPv4", "IPv6"] {
        for port in ["80", "443"] {
            assert!(rules.iter().any(|r| r["family"] == family
                && r["protocol"] == "tcp"
                && r["destination_port_start"] == port));
        }
        assert!(
            rules
                .iter()
                .any(|r| r["family"] == family && r["protocol"] == "icmp")
        );
    }
    assert!(
        rules
            .iter()
            .any(|r| r["destination_address_start"] == "10.12.0.4")
    );
    assert!(
        rules
            .iter()
            .any(|r| r["source_address_start"] == "198.51.100.5"
                && r["source_port_start"] == "51820"
                && r["source_port_end"] == "51820"
                && r["source_address_end"] == "198.51.100.5"
                && r["destination_port_start"].is_null()
                && r["destination_port_end"].is_null())
    );
    assert!(
        rules
            .iter()
            .any(|r| r["source_address_start"] == "203.0.113.53"
                && r["source_port_start"] == "53"
                && r["destination_port_end"] == "60999")
    );
    assert!(!rules.iter().any(|r| r["destination_port_start"] == "22"
        || r["destination_port_start"] == "51820"
        || r["protocol"] == "udp" && r["destination_port_start"] == "443"));
}

async fn operator(s: &TestState, action: &str, protocol: &str, port: &str, source: &str) -> i64 {
    use db::firewall::{self, NewRule, status};
    let now = Utc::now();
    let id = firewall::insert(
        &NewRule {
            node: "edge",
            action,
            protocol,
            port,
            source,
            label: None,
        },
        now,
    )
    .await
    .unwrap();
    let failed = port == "6081";
    firewall::set_status(
        id,
        if failed {
            status::FAILED
        } else {
            status::ACTIVE
        },
        None,
        now,
    )
    .await
    .unwrap();
    if !failed {
        let live = s.app.resolve::<Live>().await;
        for transport in ["tcp", "udp"] {
            if protocol == transport || protocol == "any" {
                live.0.lock().unwrap().push(json!({"direction":"in","destination":"any","source_port":"any",
                    "action":action,"protocol":transport,"port":port,"source":source,"comment":format!("orbit:rule-{id}")}));
            }
        }
    }
    id
}

async fn exercise_rules(s: &TestState, remote: &Shared, mut profile: Value) {
    operator(s, "allow", "tcp", "6081", "10.0.0.4").await;
    operator(s, "allow", "tcp", "9100", "10.44.0.32").await;
    operator(s, "deny", "any", "8318:8320", "any").await;
    operator(s, "allow", "any", "8318:8320", "198.51.100.0/24").await;
    operator(s, "allow", "tcp", "8443", "2001:db8:1::/64").await;
    let ambiguous = operator(s, "allow", "tcp", "8081", "any").await;
    tick().await;
    let show = call(s, Method::GET, NODE, None).await.1;
    assert_eq!(
        show["data"]["selection"]["pending_allow_ids"],
        json!([ambiguous]),
        "{show}"
    );
    {
        let r = remote.lock().unwrap();
        let ports: Vec<_> = r
            .rules
            .iter()
            .filter(|r| r["destination_port_start"] == "8318")
            .collect();
        assert_eq!(ports.len(), 6);
        for (index, protocol) in ["tcp", "udp"].iter().enumerate() {
            assert_eq!(ports[index]["protocol"], *protocol);
            assert_eq!(ports[index]["destination_port_end"], "8320");
            assert_eq!(ports[index]["source_address_end"], "198.51.100.255");
        }
        assert!(ports[2..].iter().all(|r| r["action"] == "drop"));
        assert!(!r.rules.iter().any(|r| matches!(
            r["destination_port_start"].as_str(),
            Some("6081" | "9100" | "8081")
        )));
        assert!(r.rules.iter().any(|r| r["family"] == "IPv6"
            && r["source_address_end"] == "2001:db8:1:0:ffff:ffff:ffff:ffff"));
    }
    profile["public_allow_ids"] = json!([ambiguous]);
    let review = call(s, Method::POST, PREVIEW, Some(profile)).await.1;
    assert_eq!(review["data"]["pending_allow_ids"], json!([]));
    let selected = select(s, &review["data"], true).await;
    assert_eq!(selected["data"]["selected"], true, "{selected}");
    assert!(
        remote
            .lock()
            .unwrap()
            .rules
            .iter()
            .any(|r| r["destination_port_start"] == "8081")
    );
    db::firewall::delete(ambiguous).await.unwrap();
    s.app
        .resolve::<Live>()
        .await
        .0
        .lock()
        .unwrap()
        .retain(|r| r["port"] != "8081");
    assert_eq!(operator(s, "allow", "tcp", "8082", "any").await, ambiguous);
    tick().await;
    assert!(
        !remote
            .lock()
            .unwrap()
            .rules
            .iter()
            .any(|r| matches!(r["destination_port_start"].as_str(), Some("8081" | "8082")))
    );
}
