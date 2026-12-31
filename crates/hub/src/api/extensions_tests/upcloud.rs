//! Exercise the real HTTP and MCP gates, SQLite, host RPC and provider HTTP adapter on loopback.
use super::*;
use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, routing::get};
use chrono::Utc;
use orbit_hub_core::upcloud_client::with_test_server;
use orbit_proto::firewall::Applied;
use tokio::net::TcpListener;

use crate::{bus, db, extensions, presence};

const ROOT: &str = "/api/v1/upcloud";
const NODE: &str = "/api/v1/upcloud/firewalls/edge";
const PREVIEW: &str = "/api/v1/upcloud/firewalls/edge/preview";
const UUID: &str = "0414e0d7-4436-4037-9dd8-6eaf47dce599";
const TOKEN: &str = "synthetic-sensitive-value";

#[laravel::test(app = crate::app::testing_mcp)]
async fn hub_only_switch_credentials_and_redaction(app: Application) {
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
            "firewall":{"mode":"coexist","detected_mode":"coexist","in_sync":true},
            "time":{"service":"chrony","synchronized":true,"source_kind":"local","public_sources":[],"problems":[]},
            "dns":{"resolver":"systemd-resolved","public_upstreams":[{"address":"203.0.113.53","port":53}],"local_port_start":40000,"local_port_end":60999,"problems":[]}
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

/// Every row of every table, except those that say what was asked of the Hub.
async fn managed_records() -> std::collections::BTreeMap<String, Vec<String>> {
    const ASKED: [&str; 7] = [
        "activities",
        "counter_labels",
        "counters",
        "firewall_rules",
        "operations",
        "upcloud_firewalls",
        "upcloud_previews",
    ];
    let tables = db::sql("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .select()
        .await
        .unwrap();
    let mut records = std::collections::BTreeMap::new();
    for table in tables {
        let table: String = table.try_get(0).unwrap();
        if ASKED.contains(&table.as_str()) || table.starts_with("sqlite_") {
            continue;
        }
        let columns = db::sql("SELECT group_concat('quote(\"' || name || '\")', ' || ''|'' || ') FROM pragma_table_info(?1)")
            .unwrap()
            .bind(&table)
            .scalar::<String>()
            .await
            .unwrap()
            .unwrap();
        let read = format!("SELECT {columns} FROM \"{table}\" ORDER BY 1");
        let rows = laravel::db::default_connection()
            .unwrap()
            .query(laravel::db::AssertSqlSafe(read))
            .select()
            .await
            .unwrap();
        let rows = rows.iter().map(|row| row.try_get(0).unwrap()).collect();
        records.insert(table, rows);
    }
    records
}

/// Clients of a media server on the shared host that is not Orbit's: one on the LAN, one network that the provider would let in once a
/// rule for it is active, and everybody.
#[laravel::test(app = fixture)]
async fn waiting_allows_change_no_provider_rule_and_no_managed_record(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    orbit_hub_core::firewall::fake::announce(&s, "edge");
    let remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let staged = async {
        seed_vpn(&s).await;
        operator(&s, "deny", "tcp", "9001", "any").await;
        let settings = json!({"manage_firewalls":true});
        call(&s, Method::PUT, ROOT, Some(settings)).await;
        let selected = select(&s, &preview(&s).await, true).await;
        assert_eq!(selected["data"]["selected"], true, "{selected}");
        tick().await;
        let desired = preview(&s).await["desired"].clone();
        let (rules, writes) = {
            let remote = remote.lock().unwrap();
            (remote.rules.clone(), remote.writes.len())
        };
        assert!(!rules.is_empty());
        let list = "/api/v1/firewall-rules?node=edge&managed=true";
        let managed = call(&s, Method::GET, list, None).await.1["data"][0]["managed"].clone();
        let records = managed_records().await;

        let mut waiting = Vec::new();
        for source in ["10.20.0.15", "198.51.100.0/24", "any"] {
            let body = json!({"node":"edge","action":"allow","port":"8096","protocol":"tcp","source":source,"label":"media server"});
            let (created, error) = tool(&s, "firewall-rule-create", body).await;
            assert!(!error, "{created}");
            let operation = &created["operation"];
            assert_eq!(operation["result"]["outcome"], "waiting", "{created}");
            waiting.push(operation["input"]["rule_id"].clone());
        }
        tick().await;

        let (listed, error) = tool(
            &s,
            "firewall-rule-list",
            json!({"node":"edge","managed":true}),
        )
        .await;
        assert!(!error, "{listed}");
        let marked: Vec<Value> = listed["data"][0]["rules"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|rule| rule["waiting"] == true)
            .map(|rule| rule["id"].clone())
            .collect();
        assert_eq!(marked.len(), 3, "{listed}");
        assert!(waiting.iter().all(|id| marked.contains(id)));
        assert_eq!(listed["data"][0]["managed"], managed);
        assert_eq!(managed_records().await, records);

        let show = call(&s, Method::GET, NODE, None).await.1;
        let selection = &show["data"]["selection"];
        assert_eq!(selection["status"], "configuration_matches", "{show}");
        assert_eq!(selection["pending_allow_ids"], json!([]), "{show}");
        assert_eq!(preview(&s).await["desired"], desired);
        {
            let remote = remote.lock().unwrap();
            assert_eq!(remote.rules, rules);
            assert_eq!(remote.writes.len(), writes);
        }

        // A rule whose change runs is not settled, so the profile is not checked past it.
        let running = waiting[0].as_i64().unwrap();
        db::firewall::reprovision(running, None, Utc::now())
            .await
            .unwrap();
        let (_, refused) = call(&s, Method::POST, PREVIEW, Some(profile())).await;
        assert_eq!(code(&refused), "upcloud.host", "{refused}");
    };
    tokio::select! {
        result=axum::serve(listener,simulator(remote.clone())).into_future()=>panic!("simulator stopped: {result:?}"),
        ()=with_test_server(addr, staged)=>{}
    }
}

async fn report_peer(s: &TestState) {
    let input = orbit_hub_nodes::vpn::bootstrap_peer_input("edge")
        .await
        .unwrap()
        .unwrap();
    let mut observed = s.node_states.latest("edge").unwrap();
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
    db::set_role("hub", "dns", "active", now).await.unwrap();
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
            for local in ["31988", "41112"] {
                assert!(
                    r.rules[..deny]
                        .iter()
                        .any(|v| v["source_address_start"] == ip
                            && v["source_address_end"] == ip
                            && v["source_port_start"] == port
                            && v["protocol"] == "udp"
                            && v["action"] == "accept"
                            && (v["destination_port_start"].is_null()
                                || v["destination_port_start"] == local))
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
    for role in ["vpn", "hub"] {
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
    for role in ["vpn", "hub"] {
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
    let mut observed = s.node_states.latest("edge").unwrap();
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

async fn report_peer_for(s: &TestState, node: &str) {
    let input = orbit_hub_nodes::vpn::bootstrap_peer_input(node)
        .await
        .unwrap()
        .unwrap();
    let mut observed = s.node_states.latest(node).unwrap();
    observed.wireguard_peer = Some(orbit_proto::state::WireGuardPeerState {
        input_digest: orbit_proto::state::wireguard_peer_input_digest(&input).unwrap(),
        public_key: db::get_node(node)
            .await
            .unwrap()
            .unwrap()
            .wireguard_public_key
            .unwrap(),
    });
    s.node_states.record(observed, Utc::now());
}

struct ManagedNode<'a> {
    node: &'a str,
    ip: &'a str,
    wg: &'a str,
    key_byte: u8,
    roles: &'a [&'a str],
    settings: &'a orbit_proto::RoleSettings,
    mode: &'a str,
}

async fn seed_managed_node(s: &TestState, spec: ManagedNode<'_>) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let now = Utc::now();
    let role_names: Vec<String> = spec.roles.iter().map(|r| (*r).to_owned()).collect();
    db::insert_node(spec.node, spec.ip, &role_names, now)
        .await
        .unwrap();
    for role in spec.roles {
        db::set_role(spec.node, role, "active", now).await.unwrap();
    }
    db::vpn::set_wireguard_ip(spec.node, Some(spec.wg.parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key(spec.node, &STANDARD.encode([spec.key_byte; 32]))
        .await
        .unwrap();
    db::node_settings::set_settings(spec.node, spec.settings)
        .await
        .unwrap();
    let seal = s.bus.agent().unwrap().seal_key(spec.node);
    db::record_seal_key(spec.node, &seal).await.unwrap();
    presence::test_seen(spec.node, "0.1.0", now).await.unwrap();
    let mut observed_roles = serde_json::Map::new();
    for role in spec.roles {
        observed_roles.insert(
            (*role).to_owned(),
            json!({"planned": "abc", "applied": "abc", "drift": []}),
        );
    }
    s.node_states.record(
        serde_json::from_value(json!({
            "node": spec.node, "observed_at": now, "settings": "s", "tools": {},
            "roles": observed_roles,
            "role_settings": spec.settings.digest(),
            "firewall": {"mode": spec.mode, "detected_mode": spec.mode, "in_sync": true},
            "time": {"service": "chrony", "synchronized": true, "source_kind": "local", "public_sources": [], "problems": []},
            "dns": {"resolver": "systemd-resolved", "public_upstreams": [{"address": "203.0.113.53", "port": 53}], "local_port_start": 40000, "local_port_end": 60999, "problems": []}
        }))
        .unwrap(),
        now,
    );
    report_peer_for(s, spec.node).await;
}

fn make_remote(uuid: &str, ip: &str, v6: &str, util: &str, rules: Vec<Value>) -> Shared {
    Arc::new(Mutex::new(Remote {
        server: json!({
            "uuid": uuid,
            "networking": {"interfaces": {"interface": [
                {"type": "public", "ip_addresses": {"ip_address": [
                    {"address": ip, "family": "IPv4"},
                    {"address": v6, "family": "IPv6"}
                ]}},
                {"type": "utility", "ip_addresses": {"ip_address": [
                    {"address": util, "family": "IPv4"}
                ]}}
            ]}},
            "firewall": if rules.is_empty() { "off" } else { "on" },
            "firewall_public_default_incoming_action": "drop",
            "firewall_public_default_outgoing_action": "accept"
        }),
        rules,
        writes: vec![],
        reject: false,
        ignore: false,
    }))
}

fn has_any_web_port(rules: &[Value]) -> bool {
    rules.iter().any(|r| {
        matches!(
            r["destination_port_start"].as_str(),
            Some("80" | "443" | "8480" | "8443" | "9443")
        )
    })
}

#[laravel::test(app = fixture)]
async fn private_app_prod_worker_and_web_keep_backend_ports_out_of_public_policy(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    let now = Utc::now();
    let worker_uuid = "1414e0d7-4436-4037-9dd8-6eaf47dce591";
    let web_uuid = "2414e0d7-4436-4037-9dd8-6eaf47dce592";
    let worker_ip = "192.0.2.11";
    let web_ip = "192.0.2.12";
    let edge_remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let worker_remote = make_remote(worker_uuid, worker_ip, "2001:db8::11", "10.12.0.11", vec![]);
    // Simulate a pre-fix private app-prod web node whose UpCloud firewall currently leaks 8480/9443 TCP and QUIC.
    let leaked_rules = vec![
        json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"8480","destination_port_end":"8480"}),
        json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"9443","destination_port_end":"9443"}),
        json!({"direction":"in","action":"accept","family":"IPv4","protocol":"udp","destination_port_start":"9443","destination_port_end":"9443"}),
        json!({"direction":"in","action":"drop"}),
        json!({"direction":"out","action":"accept"}),
    ];
    let web_remote = make_remote(web_uuid, web_ip, "2001:db8::12", "10.12.0.12", leaked_rules);
    let router = Router::new()
        .merge(simulator_for(UUID, edge_remote.clone()))
        .merge(simulator_for(worker_uuid, worker_remote.clone()))
        .merge(simulator_for(web_uuid, web_remote.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let run = async {
        seed_vpn(&s).await;
        call(
            &s,
            Method::PUT,
            ROOT,
            Some(json!({"manage_firewalls": true})),
        )
        .await;

        let worker_settings = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8443),
            ..Default::default()
        };
        let web_settings = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(9443),
            ..Default::default()
        };
        seed_managed_node(
            &s,
            ManagedNode {
                node: "prod-worker",
                ip: worker_ip,
                wg: "10.44.0.11",
                key_byte: 11,
                roles: &["app-prod"],
                settings: &worker_settings,
                mode: "enforce",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "prod-web",
                ip: web_ip,
                wg: "10.44.0.12",
                key_byte: 12,
                roles: &["app-prod"],
                settings: &web_settings,
                mode: "enforce",
            },
        )
        .await;

        // Private Route on prod-web, fronted by public custom proxy on edge (ingress).
        let priv_id = db::routes::insert(
            &db::routes::NewRoute {
                domain: "shop.prod".into(),
                publication: "private".into(),
                node: "prod-web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(priv_id, "active", now)
            .await
            .unwrap();
        // A failed public Route on prod-web must not grant public exposure.
        let failed_pub_id = db::routes::insert(
            &db::routes::NewRoute {
                domain: "failed.example.test".into(),
                publication: "public".into(),
                node: "prod-web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(failed_pub_id, "failed", now)
            .await
            .unwrap();
        let pub_id = db::routes::insert(
            &db::routes::NewRoute {
                domain: "shop.example.test".into(),
                publication: "public".into(),
                node: "edge".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("https://shop.prod".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(pub_id, "active", now).await.unwrap();
        for node in ["edge", "prod-worker", "prod-web"] {
            report_peer_for(&s, node).await;
        }

        // 1. Separate public ingress (coexist TCP 80/443, QUIC false) stays fully functional.
        let edge_review = preview(&s).await;
        assert_transport(&edge_review);
        let edge_selected = select(&s, &edge_review, false).await;
        assert_eq!(edge_selected["data"]["selected"], true, "{edge_selected}");

        // 2. Private prod-worker (8480/8443, no routes): preview, select, apply, reconcile with zero web TCP/QUIC.
        let worker_profile = json!({
            "uuid": worker_uuid,
            "public_ip": worker_ip,
            "mode": "enforce",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ]
        });
        // Negative override: explicitly requesting web ports on private prod-worker is refused.
        let mut worker_override = worker_profile.clone();
        worker_override["web"] = json!({"http": 8480, "https": 8443, "quic": false});
        assert_eq!(
            code(
                &call(
                    &s,
                    Method::POST,
                    &format!("{ROOT}/firewalls/prod-worker/preview"),
                    Some(worker_override),
                )
                .await
                .1
            ),
            "upcloud.unsafe"
        );
        let (status, worker_reply) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/prod-worker/preview"),
            Some(worker_profile),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{worker_reply}");
        let worker_desired = worker_reply["data"]["desired"]["rules"].as_array().unwrap();
        assert!(
            !has_any_web_port(worker_desired),
            "prod-worker must not expose web TCP/QUIC: {worker_desired:?}"
        );
        // Transport essentials (Utility, ICMP, DHCP, VPN hub, UDP returns) stay intact.
        assert!(
            worker_desired
                .iter()
                .any(|r| r["destination_address_start"] == "10.12.0.11")
        );
        assert!(
            worker_desired
                .iter()
                .any(|r| r["source_address_start"] == "198.51.100.5"
                    && r["source_port_start"] == "51820")
        );
        let (sel_status, sel_reply) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/prod-worker"),
            Some(json!({"preview_id": worker_reply["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(sel_status, StatusCode::OK, "{sel_reply}");
        assert!(!has_any_web_port(&worker_remote.lock().unwrap().rules));
        tick().await;
        let show_worker = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/prod-worker"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_worker["data"]["selection"]["status"],
            "configuration_matches"
        );

        // 3. Existing pre-migration selection on private prod-web (public_web = NULL, remote currently leaks 8480/9443):
        // reconcile tightens remote rules to remove leaked TCP/QUIC and locks public_web = 0.
        let web_profile = json!({
            "uuid": web_uuid,
            "public_ip": web_ip,
            "mode": "enforce",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ]
        });
        let mut web_override = web_profile.clone();
        web_override["web"] = json!({"http": 8480, "https": 9443, "quic": false});
        assert_eq!(
            code(
                &call(
                    &s,
                    Method::POST,
                    &format!("{ROOT}/firewalls/prod-web/preview"),
                    Some(web_override),
                )
                .await
                .1
            ),
            "upcloud.unsafe"
        );
        db::sql(
            "INSERT INTO upcloud_firewalls(node,uuid,selection,profile,approvals,public_web,status)
             VALUES ((SELECT id FROM nodes WHERE name = 'prod-web'),?1,'legacy-sel',?2,'{}',NULL,'configuration_matches')",
        )
        .unwrap()
        .bind(web_uuid)
        .bind(web_profile.to_string())
        .statement()
        .await
        .unwrap();
        tick().await;
        assert!(
            !has_any_web_port(&web_remote.lock().unwrap().rules),
            "legacy private prod-web selection must tighten leaked backend ports: {:?}",
            web_remote.lock().unwrap().rules
        );
        let locked: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'prod-web')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(locked, Some(0));

        // 4. Negative drift: rogue backend web ports added externally on UpCloud are removed by reconcile.
        {
            let mut r = web_remote.lock().unwrap();
            r.rules.insert(
                0,
                json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"9443","destination_port_end":"9443"}),
            );
            r.rules.insert(
                1,
                json!({"direction":"in","action":"accept","family":"IPv4","protocol":"udp","destination_port_start":"9443","destination_port_end":"9443"}),
            );
        }
        tick().await;
        assert!(!has_any_web_port(&web_remote.lock().unwrap().rules));

        // 5. Broadening guard: adding a direct public Route on selected private prod-web refuses silently opening ports.
        let web_writes_before = web_remote.lock().unwrap().writes.len();
        let direct_pub = db::routes::insert(
            &db::routes::NewRoute {
                domain: "accidental.example.test".into(),
                publication: "public".into(),
                node: "prod-web".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(direct_pub, "active", now)
            .await
            .unwrap();
        tick().await;
        let show_web = call(&s, Method::GET, &format!("{ROOT}/firewalls/prod-web"), None)
            .await
            .1;
        assert_eq!(
            show_web["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(web_remote.lock().unwrap().writes.len(), web_writes_before);

        // 6. Broadening guard: adding ingress role to selected private prod-worker refuses silently opening ports.
        let worker_writes_before = worker_remote.lock().unwrap().writes.len();
        db::set_role("prod-worker", "ingress", "active", now)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("prod-worker").unwrap();
        obs.roles.insert(
            "ingress".into(),
            serde_json::from_value(json!({"planned":"abc","applied":"abc","drift":[]})).unwrap(),
        );
        s.node_states.record(obs, Utc::now());
        tick().await;
        let show_worker = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/prod-worker"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_worker["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            worker_remote.lock().unwrap().writes.len(),
            worker_writes_before
        );
    };
    tokio::select! {
        result = axum::serve(listener, router).into_future() => panic!("simulator stopped: {result:?}"),
        () = with_test_server(addr, run) => {}
    }
}

#[laravel::test(app = fixture)]
async fn mixed_roles_direct_public_routes_and_exposure_transitions(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    let now = Utc::now();
    let dual_uuid = "3414e0d7-4436-4037-9dd8-6eaf47dce593";
    let direct_uuid = "4414e0d7-4436-4037-9dd8-6eaf47dce594";
    let dev_uuid = "5414e0d7-4436-4037-9dd8-6eaf47dce595";
    let ws_uuid = "6414e0d7-4436-4037-9dd8-6eaf47dce596";
    let db_uuid = "7414e0d7-4436-4037-9dd8-6eaf47dce597";
    let edge_remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let dual_remote = make_remote(
        dual_uuid,
        "192.0.2.21",
        "2001:db8::21",
        "10.12.0.21",
        vec![],
    );
    let direct_remote = make_remote(
        direct_uuid,
        "192.0.2.22",
        "2001:db8::22",
        "10.12.0.22",
        vec![],
    );
    let dev_remote = make_remote(dev_uuid, "192.0.2.23", "2001:db8::23", "10.12.0.23", vec![]);
    let ws_remote = make_remote(ws_uuid, "192.0.2.24", "2001:db8::24", "10.12.0.24", vec![]);
    let db_remote = make_remote(db_uuid, "192.0.2.25", "2001:db8::25", "10.12.0.25", vec![]);
    let router = Router::new()
        .merge(simulator_for(UUID, edge_remote.clone()))
        .merge(simulator_for(dual_uuid, dual_remote.clone()))
        .merge(simulator_for(direct_uuid, direct_remote.clone()))
        .merge(simulator_for(dev_uuid, dev_remote.clone()))
        .merge(simulator_for(ws_uuid, ws_remote.clone()))
        .merge(simulator_for(db_uuid, db_remote.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let run = async {
        seed_vpn(&s).await;
        call(
            &s,
            Method::PUT,
            ROOT,
            Some(json!({"manage_firewalls": true})),
        )
        .await;
        let defaults = orbit_proto::RoleSettings::default();
        seed_managed_node(
            &s,
            ManagedNode {
                node: "dual-node",
                ip: "192.0.2.21",
                wg: "10.44.0.21",
                key_byte: 21,
                roles: &["app-prod", "ingress"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "direct-prod",
                ip: "192.0.2.22",
                wg: "10.44.0.22",
                key_byte: 22,
                roles: &["app-prod"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "dev-node",
                ip: "192.0.2.23",
                wg: "10.44.0.23",
                key_byte: 23,
                roles: &["app-dev", "database"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "ws-node",
                ip: "192.0.2.24",
                wg: "10.44.0.24",
                key_byte: 24,
                roles: &["websocket"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "db-node",
                ip: "192.0.2.25",
                wg: "10.44.0.25",
                key_byte: 25,
                roles: &["database"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        for node in ["dual-node", "direct-prod", "dev-node", "ws-node", "db-node"] {
            report_peer_for(&s, node).await;
        }

        // 1. Unrelated private roles (app-dev+database, websocket, database) emit zero public web TCP or QUIC.
        for (node, uuid, ip) in [
            ("dev-node", dev_uuid, "192.0.2.23"),
            ("ws-node", ws_uuid, "192.0.2.24"),
            ("db-node", db_uuid, "192.0.2.25"),
        ] {
            let input = json!({
                "uuid": uuid, "public_ip": ip, "mode": "enforce", "ssh_via_tunnel": true,
                "udp_returns": [{"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}]
            });
            let (status, reply) = call(
                &s,
                Method::POST,
                &format!("{ROOT}/firewalls/{node}/preview"),
                Some(input),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{node}: {reply}");
            let rules = reply["data"]["desired"]["rules"].as_array().unwrap();
            assert!(!has_any_web_port(rules), "{node}: {rules:?}");
        }

        // 2. Dual role (app-prod + ingress) exposes public web in enforce mode, then tightens & locks
        //    private when ingress is removed, and refuses silent re-broadening if ingress returns.
        let dual_input = json!({
            "uuid": dual_uuid, "public_ip": "192.0.2.21", "mode": "enforce", "ssh_via_tunnel": true,
            "udp_returns": [{"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}]
        });
        let (status, dual_preview) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/dual-node/preview"),
            Some(dual_input),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dual_preview}");
        assert!(
            dual_preview["data"]["desired"]["rules"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["protocol"] == "udp" && r["destination_port_start"] == "443")
        );
        let (status, dual_sel) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/dual-node"),
            Some(json!({"preview_id": dual_preview["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dual_sel}");
        assert!(has_any_web_port(&dual_remote.lock().unwrap().rules));

        // Remove ingress role from dual-node: reconcile tightens and removes 80/443 TCP and QUIC.
        db::delete_role("dual-node", "ingress").await.unwrap();
        let mut obs = s.node_states.latest("dual-node").unwrap();
        obs.roles.remove("ingress");
        s.node_states.record(obs, Utc::now());
        tick().await;
        assert!(
            !has_any_web_port(&dual_remote.lock().unwrap().rules),
            "removing ingress from dual-node must tighten public web ports"
        );
        // Re-adding ingress later must not silently re-open web ports.
        let dual_writes = dual_remote.lock().unwrap().writes.len();
        db::set_role("dual-node", "ingress", "active", now)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("dual-node").unwrap();
        obs.roles.insert(
            "ingress".into(),
            serde_json::from_value(json!({"planned":"abc","applied":"abc","drift":[]})).unwrap(),
        );
        s.node_states.record(obs, Utc::now());
        tick().await;
        let show_dual = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/dual-node"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_dual["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(dual_remote.lock().unwrap().writes.len(), dual_writes);

        // 3. Mixed routes on non-ingress app-prod (direct-prod): pending public route fails closed (upcloud.host),
        //    active public route requires explicit web approval (never auto-opens), stale preview is refused,
        //    and dropping back to private-only refuses stale explicit web profile.
        let priv_r = db::routes::insert(
            &db::routes::NewRoute {
                domain: "direct.prod".into(),
                publication: "private".into(),
                node: "direct-prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(priv_r, "active", now).await.unwrap();
        let pub_r = db::routes::insert(
            &db::routes::NewRoute {
                domain: "direct.example.test".into(),
                publication: "public".into(),
                node: "direct-prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        report_peer_for(&s, "direct-prod").await;
        let direct_base = json!({
            "uuid": direct_uuid, "public_ip": "192.0.2.22", "mode": "enforce", "ssh_via_tunnel": true,
            "udp_returns": [{"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}]
        });
        // While public route is still pending, fail closed with upcloud.host.
        assert_eq!(
            code(
                &call(
                    &s,
                    Method::POST,
                    &format!("{ROOT}/firewalls/direct-prod/preview"),
                    Some(direct_base.clone()),
                )
                .await
                .1
            ),
            "upcloud.host"
        );
        db::routes::set_status(pub_r, "active", now).await.unwrap();
        // Once active, omitting web still refuses (never auto-opens non-ingress).
        assert_eq!(
            code(
                &call(
                    &s,
                    Method::POST,
                    &format!("{ROOT}/firewalls/direct-prod/preview"),
                    Some(direct_base.clone()),
                )
                .await
                .1
            ),
            "upcloud.unsafe"
        );
        // Deliberate explicit web policy matching host ports succeeds and honors quic: false.
        let mut direct_explicit = direct_base.clone();
        direct_explicit["web"] = json!({"http": 80, "https": 443, "quic": false});
        let (status, direct_preview) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/direct-prod/preview"),
            Some(direct_explicit.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{direct_preview}");
        let direct_rules = direct_preview["data"]["desired"]["rules"]
            .as_array()
            .unwrap();
        assert!(
            direct_rules
                .iter()
                .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "443")
        );
        assert!(
            !direct_rules
                .iter()
                .any(|r| r["protocol"] == "udp" && r["destination_port_start"] == "443")
        );
        // Stale preview check: removing the direct public route before select blocks selection with 0 provider writes.
        db::routes::delete(pub_r).await.unwrap();
        let stale_reply = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/direct-prod"),
            Some(json!({"preview_id": direct_preview["data"]["preview_id"], "adopt": false})),
        )
        .await
        .1;
        assert_eq!(code(&stale_reply), "upcloud.unsafe", "{stale_reply}");
        assert!(direct_remote.lock().unwrap().writes.is_empty());

        // Re-activate public route, preview, select, then withdraw public route: reconcile
        // automatically suppresses obsolete web rules, tightens UpCloud (preserving unrelated
        // transport rules), persists private lock (public_web = 0) and clears stale web.
        let pub_r2 = db::routes::insert(
            &db::routes::NewRoute {
                domain: "direct.example.test".into(),
                publication: "public".into(),
                node: "direct-prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(pub_r2, "active", now).await.unwrap();
        let (status, direct_preview2) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/direct-prod/preview"),
            Some(direct_explicit.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{direct_preview2}");
        let (status, sel) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/direct-prod"),
            Some(json!({"preview_id": direct_preview2["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{sel}");
        assert!(has_any_web_port(&direct_remote.lock().unwrap().rules));
        let writes_before_drop = direct_remote.lock().unwrap().writes.len();
        db::routes::delete(pub_r2).await.unwrap();
        tick().await;
        let show_direct = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/direct-prod"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_direct["data"]["selection"]["status"], "submitted",
            "{show_direct}"
        );
        assert!(show_direct["data"]["selection"]["last_error"].is_null());
        {
            let remote = direct_remote.lock().unwrap();
            assert!(remote.writes.len() > writes_before_drop);
            assert!(
                !has_any_web_port(&remote.rules),
                "withdrawing last direct public route must tighten web ports: {:?}",
                remote.rules
            );
            // Unrelated transport rules remain intact.
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["destination_address_start"] == "10.12.0.22")
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "198.51.100.5"
                        && r["source_port_start"] == "51820")
            );
        }
        let locked: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'direct-prod')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(locked, Some(0));
        let stored_profile: String =
            db::sql("SELECT profile FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'direct-prod')")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert!(
            serde_json::from_str::<Value>(&stored_profile).unwrap()["web"].is_null(),
            "stale explicit web must be cleared on private lock: {stored_profile}"
        );
        // Later re-publication must NOT silently re-open public web ports.
        let writes_before_repub = direct_remote.lock().unwrap().writes.len();
        let pub_r3 = db::routes::insert(
            &db::routes::NewRoute {
                domain: "direct-again.example.test".into(),
                publication: "public".into(),
                node: "direct-prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(pub_r3, "active", now).await.unwrap();
        tick().await;
        let show_repub = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/direct-prod"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_repub["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            direct_remote.lock().unwrap().writes.len(),
            writes_before_repub
        );
        // Fresh preview with explicit web re-opens deliberately when operator approves.
        let (status, reopen_preview) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/direct-prod/preview"),
            Some(direct_explicit),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reopen_preview}");
        let (status, reopen_sel) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/direct-prod"),
            Some(json!({"preview_id": reopen_preview["data"]["preview_id"], "adopt": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{reopen_sel}");
        assert!(has_any_web_port(&direct_remote.lock().unwrap().rules));
    };
    tokio::select! {
        result = axum::serve(listener, router).into_future() => panic!("simulator stopped: {result:?}"),
        () = with_test_server(addr, run) => {}
    }
}

#[laravel::test(app = fixture)]
async fn stored_explicit_web_tightens_on_exposure_loss_and_keeps_vpn_safe(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    let now = Utc::now();
    let legacy_coexist_uuid = "8414e0d7-4436-4037-9dd8-6eaf47dce591";
    let prev_ingress_uuid = "8414e0d7-4436-4037-9dd8-6eaf47dce592";
    let vpn_spoke_uuid = "8414e0d7-4436-4037-9dd8-6eaf47dce593";
    let leaked_coexist_rules = vec![
        json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"8480","destination_port_end":"8480"}),
        json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"9443","destination_port_end":"9443"}),
        json!({"direction":"in","action":"drop"}),
        json!({"direction":"out","action":"accept"}),
    ];
    let edge_remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let legacy_coexist_remote = make_remote(
        legacy_coexist_uuid,
        "192.0.2.31",
        "2001:db8::31",
        "10.12.0.31",
        leaked_coexist_rules,
    );
    let prev_ingress_remote = make_remote(
        prev_ingress_uuid,
        "192.0.2.32",
        "2001:db8::32",
        "10.12.0.32",
        vec![],
    );
    let vpn_spoke_remote = make_remote(
        vpn_spoke_uuid,
        "192.0.2.33",
        "2001:db8::33",
        "10.12.0.33",
        vec![],
    );
    let router = Router::new()
        .merge(simulator_for(UUID, edge_remote.clone()))
        .merge(simulator_for(
            legacy_coexist_uuid,
            legacy_coexist_remote.clone(),
        ))
        .merge(simulator_for(
            prev_ingress_uuid,
            prev_ingress_remote.clone(),
        ))
        .merge(simulator_for(vpn_spoke_uuid, vpn_spoke_remote.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let run = async {
        seed_vpn(&s).await;
        call(
            &s,
            Method::PUT,
            ROOT,
            Some(json!({"manage_firewalls": true})),
        )
        .await;
        let backend_settings = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(9443),
            ..Default::default()
        };
        let defaults = orbit_proto::RoleSettings::default();
        seed_managed_node(
            &s,
            ManagedNode {
                node: "legacy-coexist",
                ip: "192.0.2.31",
                wg: "10.44.0.31",
                key_byte: 31,
                roles: &["app-prod"],
                settings: &backend_settings,
                mode: "coexist",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "prev-ingress",
                ip: "192.0.2.32",
                wg: "10.44.0.32",
                key_byte: 32,
                roles: &["app-prod", "ingress"],
                settings: &defaults,
                mode: "coexist",
            },
        )
        .await;
        seed_managed_node(
            &s,
            ManagedNode {
                node: "vpn-spoke",
                ip: "192.0.2.33",
                wg: "10.44.0.33",
                key_byte: 33,
                roles: &["app-prod"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        for node in ["edge", "legacy-coexist", "prev-ingress", "vpn-spoke"] {
            report_peer_for(&s, node).await;
        }

        // 1. Legacy coexist app-prod with explicit web (public_web = NULL) now resolving private:
        //    reconcile suppresses obsolete web, tightens provider chain, preserves unrelated rules,
        //    locks public_web = 0, repairs drift, and refuses silent re-opening.
        let legacy_coexist_profile = json!({
            "uuid": legacy_coexist_uuid,
            "public_ip": "192.0.2.31",
            "mode": "coexist",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ],
            "web": {"http": 8480, "https": 9443, "quic": false}
        });
        db::sql(
            "INSERT INTO upcloud_firewalls(node,uuid,selection,profile,approvals,public_web,status)
             VALUES ((SELECT id FROM nodes WHERE name = 'legacy-coexist'),?1,'legacy-coexist-sel',?2,'{}',NULL,'configuration_matches')",
        )
        .unwrap()
        .bind(legacy_coexist_uuid)
        .bind(legacy_coexist_profile.to_string())
        .statement()
        .await
        .unwrap();
        tick().await;
        {
            let remote = legacy_coexist_remote.lock().unwrap();
            assert!(
                !has_any_web_port(&remote.rules),
                "legacy coexist private app-prod must tighten obsolete web ports: {:?}",
                remote.rules
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["destination_address_start"] == "10.12.0.31")
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "198.51.100.5"
                        && r["source_port_start"] == "51820")
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "203.0.113.53"
                        && r["source_port_start"] == "53")
            );
        }
        let locked: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'legacy-coexist')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(locked, Some(0));
        let stored_coexist_profile: String =
            db::sql("SELECT profile FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'legacy-coexist')")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert!(
            serde_json::from_str::<Value>(&stored_coexist_profile).unwrap()["web"].is_null(),
            "{stored_coexist_profile}"
        );
        // Drift repair: rogue web port added externally is removed on next reconcile.
        legacy_coexist_remote.lock().unwrap().rules.insert(
            0,
            json!({"direction":"in","action":"accept","family":"IPv4","protocol":"tcp","destination_port_start":"9443","destination_port_end":"9443"}),
        );
        tick().await;
        assert!(!has_any_web_port(
            &legacy_coexist_remote.lock().unwrap().rules
        ));
        // Confirm steady-state match.
        tick().await;
        let show_coexist = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/legacy-coexist"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_coexist["data"]["selection"]["status"],
            "configuration_matches"
        );
        // Deselect legacy-coexist before multi-node VPN test below so only relevant nodes stay active.
        let (del_status, _) = call(
            &s,
            Method::DELETE,
            &format!("{ROOT}/firewalls/legacy-coexist"),
            None,
        )
        .await;
        assert_eq!(del_status, StatusCode::OK);

        // 2. Previous coexist ingress retaining app-prod role (explicit web 80/443 QUIC false):
        //    First verify stale Ingress explicit web refuses switching to DirectRoutes if a direct
        //    public route exists when ingress is removed, and refuses port mismatch.
        let prev_ingress_profile = json!({
            "uuid": prev_ingress_uuid,
            "public_ip": "192.0.2.32",
            "mode": "coexist",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ],
            "web": {"http": 80, "https": 443, "quic": false}
        });
        let (status, prev_preview) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/prev-ingress/preview"),
            Some(prev_ingress_profile),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prev_preview}");
        let (status, prev_sel) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/prev-ingress"),
            Some(json!({"preview_id": prev_preview["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prev_sel}");
        assert!(has_any_web_port(&prev_ingress_remote.lock().unwrap().rules));

        // 2a. Changing ports while still ingress must NOT authorize different ports via stale explicit web.
        let changed_ports = orbit_proto::RoleSettings {
            caddy_http_port: Some(8480),
            caddy_https_port: Some(8443),
            ..Default::default()
        };
        db::node_settings::set_settings("prev-ingress", &changed_ports)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("prev-ingress").unwrap();
        obs.role_settings = Some(changed_ports.digest());
        s.node_states.record(obs, Utc::now());
        let writes_before_port_mismatch = prev_ingress_remote.lock().unwrap().writes.len();
        tick().await;
        let show_mismatch = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/prev-ingress"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_mismatch["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            prev_ingress_remote.lock().unwrap().writes.len(),
            writes_before_port_mismatch
        );
        // Restore 80/443 settings.
        db::node_settings::set_settings("prev-ingress", &defaults)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("prev-ingress").unwrap();
        obs.role_settings = Some(defaults.digest());
        s.node_states.record(obs, Utc::now());

        // 2b. Switching exposure from Ingress -> DirectRoutes (removing ingress while a direct public
        //     route exists) must refuse with upcloud.unsafe rather than reusing Ingress web approval.
        let leftover_pub = db::routes::insert(
            &db::routes::NewRoute {
                domain: "leftover.example.test".into(),
                publication: "public".into(),
                node: "prev-ingress".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(leftover_pub, "active", now)
            .await
            .unwrap();
        db::delete_role("prev-ingress", "ingress").await.unwrap();
        let mut obs = s.node_states.latest("prev-ingress").unwrap();
        obs.roles.remove("ingress");
        s.node_states.record(obs, Utc::now());
        let writes_before_switch = prev_ingress_remote.lock().unwrap().writes.len();
        tick().await;
        let show_switch = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/prev-ingress"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_switch["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            prev_ingress_remote.lock().unwrap().writes.len(),
            writes_before_switch
        );

        // 2c. Removing that public route leaves previous ingress retaining app-prod with no exposure:
        //     reconcile suppresses obsolete web, tightens UpCloud, locks private, and blocks later re-opening.
        db::routes::delete(leftover_pub).await.unwrap();
        tick().await;
        assert!(
            !has_any_web_port(&prev_ingress_remote.lock().unwrap().rules),
            "previous coexist ingress retaining app-prod must tighten web ports on no exposure"
        );
        let prev_locked: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'prev-ingress')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(prev_locked, Some(0));
        // Re-adding ingress later must refuse silent re-opening.
        let writes_before_reingress = prev_ingress_remote.lock().unwrap().writes.len();
        db::set_role("prev-ingress", "ingress", "active", now)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("prev-ingress").unwrap();
        obs.roles.insert(
            "ingress".into(),
            serde_json::from_value(json!({"planned":"abc","applied":"abc","drift":[]})).unwrap(),
        );
        s.node_states.record(obs, Utc::now());
        tick().await;
        let show_reingress = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/prev-ingress"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_reingress["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            prev_ingress_remote.lock().unwrap().writes.len(),
            writes_before_reingress
        );
        call(
            &s,
            Method::DELETE,
            &format!("{ROOT}/firewalls/prev-ingress"),
            None,
        )
        .await;

        // 3. Safe VPN preparation while a stored DirectRoutes selection with explicit web has just
        //    lost its last public route (before any scheduled tick runs):
        //    First also check that DirectRoutes -> Ingress switch is refused.
        let spoke_pub = db::routes::insert(
            &db::routes::NewRoute {
                domain: "spoke.example.test".into(),
                publication: "public".into(),
                node: "vpn-spoke".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(spoke_pub, "active", now)
            .await
            .unwrap();
        let spoke_profile = json!({
            "uuid": vpn_spoke_uuid,
            "public_ip": "192.0.2.33",
            "mode": "enforce",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ],
            "web": {"http": 80, "https": 443, "quic": false}
        });
        let (status, spoke_preview) = call(
            &s,
            Method::POST,
            &format!("{ROOT}/firewalls/vpn-spoke/preview"),
            Some(spoke_profile),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{spoke_preview}");
        let (status, spoke_sel) = call(
            &s,
            Method::PUT,
            &format!("{ROOT}/firewalls/vpn-spoke"),
            Some(json!({"preview_id": spoke_preview["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{spoke_sel}");
        assert!(has_any_web_port(&vpn_spoke_remote.lock().unwrap().rules));

        // 3a. Adding ingress on a DirectRoutes-approved selection must refuse exposure switch.
        db::set_role("vpn-spoke", "ingress", "active", now)
            .await
            .unwrap();
        let mut obs = s.node_states.latest("vpn-spoke").unwrap();
        obs.roles.insert(
            "ingress".into(),
            serde_json::from_value(json!({"planned":"abc","applied":"abc","drift":[]})).unwrap(),
        );
        s.node_states.record(obs, Utc::now());
        tick().await;
        let show_spoke_switch = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/vpn-spoke"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_spoke_switch["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        // Remove ingress again and restore active DirectRoutes state, plus add an operator allow rule
        // on vpn-spoke to prove unrelated operator rules survive VPN staging + tightening.
        db::delete_role("vpn-spoke", "ingress").await.unwrap();
        let mut obs = s.node_states.latest("vpn-spoke").unwrap();
        obs.roles.remove("ingress");
        s.node_states.record(obs, Utc::now());
        let op_id = db::firewall::insert(
            &db::firewall::NewRule {
                node: "vpn-spoke",
                action: "allow",
                protocol: "tcp",
                port: "9100",
                source: "198.51.100.42",
                label: None,
            },
            now,
        )
        .await
        .unwrap();
        db::firewall::set_status(op_id, db::firewall::status::ACTIVE, None, now)
            .await
            .unwrap();
        s.app.resolve::<Live>().await.0.lock().unwrap().push(json!({
            "direction":"in","destination":"any","source_port":"any",
            "action":"allow","protocol":"tcp","port":"9100","source":"198.51.100.42",
            "comment":format!("orbit:rule-{op_id}")
        }));

        // 3b. Withdraw the last public route immediately before calling PATCH /vpn (no tick in between!):
        //     prepare_vpn must NOT fail with upcloud.unsafe; it stages the new hub tuple, suppresses
        //     obsolete web ports, preserves unrelated operator & transport rules, and locks private.
        db::routes::delete(spoke_pub).await.unwrap();
        let next_endpoint = "[2001:db8::5]:51821";
        let (_, vpn_reply) = call(
            &s,
            Method::PATCH,
            "/api/v1/vpn",
            Some(json!({"endpoint": next_endpoint, "listen_port": 51821})),
        )
        .await;
        assert_eq!(code(&vpn_reply), "upcloud.transition", "{vpn_reply}");
        {
            let remote = vpn_spoke_remote.lock().unwrap();
            assert!(
                !has_any_web_port(&remote.rules),
                "prepare_vpn must suppress obsolete web rules while staging hub: {:?}",
                remote.rules
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "198.51.100.5"
                        && r["source_port_start"] == "51820")
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "2001:db8::5"
                        && r["source_port_start"] == "51821")
            );
            assert!(
                remote
                    .rules
                    .iter()
                    .any(|r| r["source_address_start"] == "198.51.100.42"
                        && r["destination_port_start"] == "9100"),
                "unrelated operator rule must be preserved during tightening: {:?}",
                remote.rules
            );
        }
        let spoke_locked: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'vpn-spoke')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(spoke_locked, Some(0));
        // After propagation window and matching check, prepare_vpn_endpoint completes cleanly.
        tick().await;
        db::sql(
            "UPDATE upcloud_firewalls SET staged_at=unixepoch()-130, submitted_at=unixepoch()-125
             WHERE node=(SELECT id FROM nodes WHERE name = 'vpn-spoke')",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        extensions::registry()
            .find("upcloud")
            .unwrap()
            .prepare_vpn_endpoint(Some(next_endpoint), 51821)
            .await
            .unwrap();
    };
    tokio::select! {
        result = axum::serve(listener, router).into_future() => panic!("simulator stopped: {result:?}"),
        () = with_test_server(addr, run) => {}
    }
}

#[laravel::test(app = fixture)]
async fn pre_migration_enforce_direct_routes_and_live_coexist_ingress(app: Application) {
    let s = state(&app).await;
    seed(&s).await;
    let now = Utc::now();
    let legacy_direct_uuid = "9414e0d7-4436-4037-9dd8-6eaf47dce591";
    let edge_remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let legacy_direct_remote = make_remote(
        legacy_direct_uuid,
        "192.0.2.41",
        "2001:db8::41",
        "10.12.0.41",
        vec![],
    );
    let router = Router::new()
        .merge(simulator_for(UUID, edge_remote.clone()))
        .merge(simulator_for(
            legacy_direct_uuid,
            legacy_direct_remote.clone(),
        ));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let run = async {
        seed_vpn(&s).await;
        call(
            &s,
            Method::PUT,
            ROOT,
            Some(json!({"manage_firewalls": true})),
        )
        .await;
        let defaults = orbit_proto::RoleSettings::default();
        seed_managed_node(
            &s,
            ManagedNode {
                node: "legacy-direct",
                ip: "192.0.2.41",
                wg: "10.44.0.41",
                key_byte: 41,
                roles: &["app-prod"],
                settings: &defaults,
                mode: "enforce",
            },
        )
        .await;
        for node in ["edge", "legacy-direct"] {
            report_peer_for(&s, node).await;
        }
        let direct_pub = db::routes::insert(
            &db::routes::NewRoute {
                domain: "legacy-direct.example.test".into(),
                publication: "public".into(),
                node: "legacy-direct".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(direct_pub, "active", now)
            .await
            .unwrap();

        // 1. Live coexist ingress (pre-migration row public_web = NULL, 80/443 QUIC false):
        //    reconciles cleanly, keeps TCP 80/443 and QUIC false intact, and records Ingress approval (1).
        let edge_review = preview(&s).await;
        assert_transport(&edge_review);
        select(&s, &edge_review, false).await;
        tick().await;
        db::sql("UPDATE upcloud_firewalls SET public_web=NULL WHERE node=(SELECT id FROM nodes WHERE name = 'edge')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let edge_writes_before = edge_remote.lock().unwrap().writes.len();
        tick().await;
        assert_eq!(edge_remote.lock().unwrap().writes.len(), edge_writes_before);
        let edge_flag: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'edge')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(edge_flag, Some(1));
        {
            let rules = &edge_remote.lock().unwrap().rules;
            assert!(
                rules
                    .iter()
                    .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "80")
            );
            assert!(
                rules
                    .iter()
                    .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "443")
            );
            assert!(
                !rules
                    .iter()
                    .any(|r| r["protocol"] == "udp" && r["destination_port_start"] == "443")
            );
        }

        // 2. New preview on enforce DirectRoutes without web STILL refuses (no new unapproved openings).
        let legacy_direct_profile = json!({
            "uuid": legacy_direct_uuid,
            "public_ip": "192.0.2.41",
            "mode": "enforce",
            "ssh_via_tunnel": true,
            "udp_returns": [
                {"source": "203.0.113.53", "source_port": 53, "local_start": 40000, "local_end": 60999}
            ]
        });
        assert_eq!(
            code(
                &call(
                    &s,
                    Method::POST,
                    &format!("{ROOT}/firewalls/legacy-direct/preview"),
                    Some(legacy_direct_profile.clone()),
                )
                .await
                .1
            ),
            "upcloud.unsafe"
        );

        // 3. Pre-migration owned enforce selection (public_web = NULL, no web field) with settled
        //    direct public route: preserves public 80/443 TCP + QUIC, persists LegacyEnforceDirect (3),
        //    survives repeated reconciliations and drift repair, tightens to private when route is removed,
        //    and refuses silent re-opening if a direct public route is added back later.
        db::sql(
            "INSERT INTO upcloud_firewalls(node,uuid,selection,profile,approvals,public_web,status)
             VALUES ((SELECT id FROM nodes WHERE name = 'legacy-direct'),?1,'legacy-direct-sel',?2,'{}',NULL,'configuration_matches')",
        )
        .unwrap()
        .bind(legacy_direct_uuid)
        .bind(legacy_direct_profile.to_string())
        .statement()
        .await
        .unwrap();
        tick().await;
        {
            let rules = &legacy_direct_remote.lock().unwrap().rules;
            assert!(
                rules
                    .iter()
                    .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "80")
            );
            assert!(
                rules
                    .iter()
                    .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "443")
            );
            assert!(
                rules
                    .iter()
                    .any(|r| r["protocol"] == "udp" && r["destination_port_start"] == "443")
            );
        }
        let flag_after_migration: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'legacy-direct')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(flag_after_migration, Some(3));

        // Repeated reconciliation keeps matching with zero errors and repairs drift.
        let writes_after_first = legacy_direct_remote.lock().unwrap().writes.len();
        tick().await;
        assert_eq!(
            legacy_direct_remote.lock().unwrap().writes.len(),
            writes_after_first
        );
        let show_steady = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/legacy-direct"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_steady["data"]["selection"]["status"],
            "configuration_matches"
        );
        // Simulate external drift dropping port 443: reconcile restores it.
        legacy_direct_remote
            .lock()
            .unwrap()
            .rules
            .retain(|r| r["destination_port_start"] != "443");
        tick().await;
        assert!(
            legacy_direct_remote
                .lock()
                .unwrap()
                .rules
                .iter()
                .any(|r| r["protocol"] == "tcp" && r["destination_port_start"] == "443")
        );

        // Transition back to private: deleting the last direct public route tightens UpCloud and locks private (0).
        db::routes::delete(direct_pub).await.unwrap();
        tick().await;
        assert!(
            !has_any_web_port(&legacy_direct_remote.lock().unwrap().rules),
            "removing last direct public route must tighten migrated enforce selection"
        );
        let flag_after_private: Option<i64> =
            db::sql("SELECT public_web FROM upcloud_firewalls WHERE node=(SELECT id FROM nodes WHERE name = 'legacy-direct')")
                .unwrap()
                .scalar()
                .await
                .unwrap();
        assert_eq!(flag_after_private, Some(0));

        // Re-adding a direct public route after becoming private MUST refuse (never silently re-open).
        let writes_before_reopen = legacy_direct_remote.lock().unwrap().writes.len();
        let direct_pub2 = db::routes::insert(
            &db::routes::NewRoute {
                domain: "legacy-direct-again.example.test".into(),
                publication: "public".into(),
                node: "legacy-direct".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.253.0.10:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        db::routes::set_status(direct_pub2, "active", now)
            .await
            .unwrap();
        tick().await;
        let show_refused = call(
            &s,
            Method::GET,
            &format!("{ROOT}/firewalls/legacy-direct"),
            None,
        )
        .await
        .1;
        assert_eq!(
            show_refused["data"]["selection"]["last_error"],
            "upcloud.unsafe"
        );
        assert_eq!(
            legacy_direct_remote.lock().unwrap().writes.len(),
            writes_before_reopen
        );
    };
    tokio::select! {
        result = axum::serve(listener, router).into_future() => panic!("simulator stopped: {result:?}"),
        () = with_test_server(addr, run) => {}
    }
}

#[laravel::test(app = fixture)]
async fn udp_return_validation_simulator_four_resolvers_four_ntp_rotation_and_legacy_recovery(
    app: Application,
) {
    let s = state(&app).await;
    seed(&s).await;

    let edge_remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let prod_uuid = "66666666-6666-4666-8666-666666666666";
    let remote = make_remote(prod_uuid, "192.0.2.66", "2001:db8::66", "10.0.0.66", vec![]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .merge(simulator_for(UUID, edge_remote))
        .merge(simulator_for(prod_uuid, remote.clone()));

    let run = async {
        seed_vpn(&s).await;
        let (status, _) = call(
            &s,
            Method::PUT,
            ROOT,
            Some(json!({"manage_firewalls": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let settings = orbit_proto::RoleSettings::default();
        seed_managed_node(
            &s,
            ManagedNode {
                node: "app-prod-priv",
                ip: "192.0.2.66",
                wg: "10.44.0.66",
                key_byte: 66,
                roles: &["app-prod"],
                settings: &settings,
                mode: "enforce",
            },
        )
        .await;

        let set_telemetry = |time: Value, dns: Value| {
            let now = Utc::now();
            let mut state = s.node_states.latest("app-prod-priv").unwrap();
            state.observed_at = now;
            state.time = serde_json::from_value(time).unwrap();
            state.dns = serde_json::from_value(dns).unwrap();
            s.node_states.record(state, now);
        };

        let dns_four = json!({
            "resolver": "systemd-resolved",
            "public_upstreams": [
                {"address": "94.237.127.9", "port": 53},
                {"address": "94.237.40.9", "port": 53},
                {"address": "2a04:3540:53::1", "port": 53},
                {"address": "2a04:3544:53::1", "port": 53}
            ],
            "local_port_start": 32768,
            "local_port_end": 60999,
            "problems": []
        });
        let time_four_fixed = json!({
            "service": "chrony",
            "synchronized": true,
            "offset_micros": -95,
            "stratum": 3,
            "reference": "162.159.200.1",
            "reachable_sources": 4,
            "total_sources": 4,
            "source_kind": "fixed",
            "public_sources": [
                {"address": "162.159.200.1", "port": 123},
                {"address": "162.159.200.123", "port": 123},
                {"address": "2606:4700:f1::1", "port": 123},
                {"address": "2606:4700:f1::123", "port": 123}
            ],
            "local_port_start": 32768,
            "local_port_end": 60999,
            "problems": []
        });
        set_telemetry(time_four_fixed.clone(), dns_four.clone());
        let base_returns = vec![
            json!({"source": "94.237.127.9", "source_port": 53, "local_start": 32768, "local_end": 60999}),
            json!({"source": "94.237.40.9", "source_port": 53, "local_start": 32768, "local_end": 60999}),
            json!({"source": "2a04:3540:53::1", "source_port": 53, "local_start": 32768, "local_end": 60999}),
            json!({"source": "2a04:3544:53::1", "source_port": 53, "local_start": 32768, "local_end": 60999}),
            json!({"source": "162.159.200.1", "source_port": 123, "local_start": 32768, "local_end": 60999}),
            json!({"source": "162.159.200.123", "source_port": 123, "local_start": 32768, "local_end": 60999}),
            json!({"source": "2606:4700:f1::1", "source_port": 123, "local_start": 32768, "local_end": 60999}),
            json!({"source": "2606:4700:f1::123", "source_port": 123, "local_start": 32768, "local_end": 60999}),
        ];
        let preview_path = format!("{ROOT}/firewalls/app-prod-priv/preview");
        let node_path = format!("{ROOT}/firewalls/app-prod-priv");
        let make_profile = |returns: Vec<Value>| {
            json!({
                "uuid": prod_uuid,
                "public_ip": "192.0.2.66",
                "mode": "enforce",
                "ssh_via_tunnel": true,
                "udp_returns": returns
            })
        };

        // 1. Missing IP / family (drop one IPv6 NTP source).
        let mut missing_v6 = base_returns.clone();
        missing_v6.pop();
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(missing_v6)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "upcloud.unsafe");
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["status"],
            "uncovered"
        );
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["kind"],
            "uncovered_upstream"
        );
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["address"],
            "2606:4700:f1::123"
        );

        // 2. Wrong IP (replace a DNS resolver with a different IP).
        let mut wrong_ip = base_returns.clone();
        wrong_ip[0]["source"] = json!("1.1.1.1");
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(wrong_ip)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(code(&res), "upcloud.unsafe");
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["address"],
            "94.237.127.9"
        );

        // 3. Wrong remote UDP port (1230 instead of 123).
        let mut wrong_port = base_returns.clone();
        wrong_port[4]["source_port"] = json!(1230);
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(wrong_port)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["kind"],
            "uncovered_source_port"
        );

        // 4. Narrow local port range (40000..60999 instead of 32768..60999).
        let mut narrow_range = base_returns.clone();
        narrow_range[1]["local_start"] = json!(40000);
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(narrow_range)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["kind"],
            "uncovered_local_port_range"
        );

        // 5. Rotating NTP pool is refused even when all 4 current IPs are present.
        let mut rotating_time = time_four_fixed.clone();
        rotating_time["source_kind"] = json!("rotating");
        set_telemetry(rotating_time, dns_four.clone());
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(base_returns.clone())),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["gaps"][0]["kind"],
            "rotating_time_sources"
        );

        // 6. Missing telemetry (old agent) refuses fresh preview with Incomplete coverage.
        set_telemetry(Value::Null, Value::Null);
        let (st, res) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(base_returns.clone())),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{res}");
        assert_eq!(
            res["error"]["details"]["udp_return_coverage"]["status"],
            "incomplete"
        );
        assert!(remote.lock().unwrap().writes.is_empty());

        // 7. Restore fixed telemetry and select with a manual old+new rotation superset.
        set_telemetry(time_four_fixed.clone(), dns_four.clone());
        let mut superset = base_returns.clone();
        superset.push(json!({"source": "198.51.100.123", "source_port": 123, "local_start": 32768, "local_end": 60999}));
        superset.push(json!({"source": "203.0.113.53", "source_port": 53, "local_start": 32768, "local_end": 60999}));
        let (st, review) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(superset.clone())),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{review}");
        assert_eq!(review["data"]["udp_return_coverage"]["status"], "covered");
        assert!(
            review["data"]["udp_return_coverage"]["gaps"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let (st, selected) = call(
            &s,
            Method::PUT,
            &node_path,
            Some(json!({"preview_id": review["data"]["preview_id"], "adopt": false})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{selected}");
        assert_eq!(selected["data"]["udp_return_coverage"]["status"], "covered");

        // Online quiet node with a >75 s old report still evaluates UDP return coverage as covered
        // and passes policy inspection, while taking it offline marks coverage incomplete.
        let old_at = Utc::now() - chrono::TimeDelta::minutes(10);
        let mut old_state = s.node_states.latest("app-prod-priv").unwrap();
        old_state.observed_at = old_at;
        s.node_states.record(old_state, old_at);
        let (st, quiet_shown) = call(&s, Method::GET, &node_path, None).await;
        assert_eq!(st, StatusCode::OK, "{quiet_shown}");
        assert_eq!(
            quiet_shown["data"]["udp_return_coverage"]["status"],
            "covered"
        );
        let (st, quiet_preview) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(superset.clone())),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{quiet_preview}");

        crate::presence::test_heartbeat("app-prod-priv", old_at)
            .await
            .unwrap();
        let (st, offline_shown) = call(&s, Method::GET, &node_path, None).await;
        assert_eq!(st, StatusCode::OK, "{offline_shown}");
        assert_eq!(
            offline_shown["data"]["udp_return_coverage"]["status"],
            "incomplete"
        );
        let (st, offline_preview) = call(
            &s,
            Method::POST,
            &preview_path,
            Some(make_profile(superset)),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{offline_preview}");
        crate::presence::test_heartbeat("app-prod-priv", Utc::now())
            .await
            .unwrap();

        // Verify all 10 explicit UDP return rules (8 observed + 2 manual rotation extras) are
        // written verbatim and #185 private app-prod gains zero public web ports.
        let rules = remote.lock().unwrap().rules.clone();
        assert!(
            !has_any_web_port(&rules),
            "private app-prod gained web ports: {rules:?}"
        );
        assert!(rules.iter().any(|r| {
            r["source_address_start"] == "198.51.100.123"
                && r["source_port_start"] == "123"
                && r["destination_port_start"] == "32768"
                && r["destination_port_end"] == "60999"
        }));
        assert!(rules.iter().any(|r| {
            r["source_address_start"] == "203.0.113.53"
                && r["source_port_start"] == "53"
                && r["destination_port_start"] == "32768"
                && r["destination_port_end"] == "60999"
        }));

        // 8. Telemetry loss on an already-selected Node:
        //    - show reports incomplete coverage honestly (never silent success),
        //    - drift recovery still restores the full manual chain without narrowing,
        //    - VPN rotation (prepare_vpn) is NOT blocked by missing telemetry,
        //    - private app-prod still never gains public web ports.
        set_telemetry(Value::Null, Value::Null);
        let (st, shown) = call(&s, Method::GET, &node_path, None).await;
        assert_eq!(st, StatusCode::OK, "{shown}");
        assert_eq!(shown["data"]["udp_return_coverage"]["status"], "incomplete");
        assert_eq!(
            shown["data"]["udp_return_coverage"]["gaps"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let before_chain = remote.lock().unwrap().rules.clone();
        remote.lock().unwrap().rules.clear();
        tick().await;
        assert_eq!(
            remote.lock().unwrap().rules,
            before_chain,
            "telemetry loss must never narrow or mutate an owned chain"
        );
        assert!(!has_any_web_port(&remote.lock().unwrap().rules));

        // VPN endpoint staging succeeds even while DNS/time telemetry is missing.
        let (st, vpn_res) = call(
            &s,
            Method::PATCH,
            "/api/v1/vpn",
            Some(json!({"endpoint": "198.51.100.2:51821", "listen_port": 51821})),
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT, "{vpn_res}");
        assert_eq!(
            code(&vpn_res),
            "upcloud.transition",
            "missing telemetry must not block VPN staging with upcloud.unsafe: {vpn_res}"
        );
        assert!(
            remote.lock().unwrap().rules.iter().any(|r| {
                r["source_address_start"] == "198.51.100.2" && r["source_port_start"] == "51821"
            }),
            "staged VPN hub rule must be written despite missing DNS/time telemetry"
        );
    };
    tokio::select! {
        result = axum::serve(listener, router).into_future() => panic!("simulator stopped: {result:?}"),
        () = with_test_server(addr, run) => {}
    }
}

fn simulator_for(uuid: &str, remote: Shared) -> Router {
    let path = format!("/1.3/server/{uuid}");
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

/// `edge` keeps its firewall itself, as a shared host whose agent can retire `ufw`.
fn retiring() -> Application {
    crate::app::testing_mcp_from(crate::app::testing_builder(|state| {
        let agent = bus::fake::Agent::new(|_, _| Ok(json!({})));
        let bus = bus::Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(bus.with_agent(agent));
    }))
}

/// `edge` reports the firewall it has now.
async fn edge_reports(s: &TestState) {
    let mut observed = s.node_states.latest("edge").unwrap();
    observed.firewall = orbit_hub_core::firewall::fake::report(s, "edge").firewall;
    observed.observed_at = Utc::now();
    s.node_states.record(observed, Utc::now());
}

/// What Orbit keeps of the profile: its mode, its selection and its status.
async fn kept_profile() -> (Value, String, String) {
    let row = db::sql("SELECT profile, selection, status FROM upcloud_firewalls")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    let profile: Value = serde_json::from_str(&row.try_get::<String>(0).unwrap()).unwrap();
    (
        profile["mode"].clone(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    )
}

/// Runs the queued job of a retirement here, where the simulator answers. The one that the API starts runs in a task of its own.
async fn retires(s: &TestState) -> Result<Value, String> {
    use orbit_hub_core::{firewall::snapshot::switch::retire, operations};
    let digest = orbit_proto::firewall::Digest::of(b"");
    let kind = operations::kinds::firewall::UFW_RETIRE;
    let input = json!({"ufw_rules_sha256": digest});
    let queued = operations::record_waiting("edge", kind, input)
        .await
        .unwrap();
    let mut op = queued.clone();
    let ended = Box::pin(retire::resume((**s).clone(), queued)).await;
    let told = ended.clone().map_err(|error| error.code().to_owned());
    operations::conclude(&mut op, ended);
    db::finish_operation(&op).await.unwrap();
    told
}

/// What the Hub has on record of `edge`: its confirmed and its reserved snapshot, the highest number, the mode and the selection of the
/// profile, and whether each of its rules is active and on the node, or waits.
#[derive(Debug, Clone, PartialEq)]
struct Durable {
    confirmed: Option<Applied>,
    reserved: Option<(Applied, Applied)>,
    highest: u64,
    mode: Value,
    selection: String,
    rules: Vec<(i64, String, bool, Option<bool>)>,
}

async fn durable() -> Durable {
    let row = db::get_node("edge").await.unwrap().unwrap().firewall;
    let rules = db::firewall::list(Some("edge")).await.unwrap();
    let (mode, selection, _) = kept_profile().await;
    Durable {
        confirmed: row.wanted,
        reserved: row.switch.map(|open| (open.former, open.candidate.applied)),
        highest: row.highest,
        mode,
        selection,
        rules: rules
            .into_iter()
            .map(|rule| (rule.id, rule.status, rule.waiting, rule.held))
            .collect(),
    }
}

/// Has the Hub stop once the node carried the order of a retirement out, with the answer lost. Answers the Operation as it is on record.
async fn stops_during_a_retirement(s: &TestState) -> db::Operation {
    use orbit_hub_core::{firewall::snapshot::switch::retire, operations};
    let agent = s.bus.agent().unwrap();
    let digest = orbit_proto::firewall::Digest::of(b"");
    let kind = operations::kinds::firewall::UFW_RETIRE;
    let input = json!({"ufw_rules_sha256": digest});
    let queued = operations::record_waiting("edge", kind, input)
        .await
        .unwrap();
    agent.hold_kind(orbit_proto::action::FIREWALL_UFW_RETIRE);
    tokio::select! {
        ended = Box::pin(retire::resume((**s).clone(), queued.clone())) => panic!("it has no answer: {ended:?}"),
        () = agent.wait_for_held_receipt() => {}
    }
    agent.hold(false);
    agent.drain_pending();
    let op = db::get_operation(queued.id).await.unwrap().unwrap();
    assert_eq!(op.status, db::Status::Running);
    op
}

/// Has a Hub that starts with the records alone take up `op`, and answers how that ended.
async fn resumes_after_a_restart(s: &TestState, mut op: db::Operation) -> Result<Value, String> {
    use orbit_hub_core::{firewall::snapshot::switch::retire, operations};
    let hub = crate::AppState {
        locks: Default::default(),
        firewall_attempts: Default::default(),
        ..(**s).clone()
    };
    let ended = Box::pin(retire::resume(hub, op.clone())).await;
    let told = ended.clone().map_err(|error| error.code().to_owned());
    operations::conclude(&mut op, ended);
    db::finish_operation(&op).await.unwrap();
    told
}

/// The profile is checked as it is and as it will be, and changes in the write that makes the waiting allows active.
#[laravel::test(app = retiring)]
async fn a_profile_follows_a_retirement_of_ufw_and_nothing_less(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    agent.keep_firewall("edge", orbit_hub_core::firewall::fake::Node::default());
    seed(&s).await;
    db::set_nats_key("edge", "synthetic-edge").await.unwrap();
    // Its agent enrolled anew with that key.
    let seal = agent.seal_key("edge");
    db::record_seal_key("edge", &seal).await.unwrap();
    presence::test_seen("edge", "0.1.0", Utc::now())
        .await
        .unwrap();
    let remote = make_remote(UUID, "192.0.2.3", "2001:db8::1", "10.12.0.4", vec![]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let retired = Box::pin(async {
        seed_vpn(&s).await;
        let observed = s.node_states.latest("edge").unwrap();
        orbit_hub_core::firewall::fake::make_retirable(&s, "edge").await;
        // An older report than the last one would count for nothing.
        s.node_states.record(
            orbit_proto::state::NodeState {
                observed_at: Utc::now(),
                ..observed
            },
            Utc::now(),
        );
        edge_reports(&s).await;
        let settings = json!({"manage_firewalls":true});
        call(&s, Method::PUT, ROOT, Some(settings)).await;
        let selected = select(&s, &preview(&s).await, true).await;
        assert_eq!(selected["data"]["selected"], true, "{selected}");
        tick().await;
        let before = kept_profile().await;
        assert_eq!(
            (&before.0, before.2.as_str()),
            (&json!("coexist"), "configuration_matches")
        );
        let chain = remote.lock().unwrap().rules.clone();

        const RETIRE: &str = "/api/v1/nodes/edge/ufw/retire";
        let allow = async |port: &str, source: &str| {
            let body = json!({"action":"allow","port":port,"protocol":"tcp","source":source});
            let path = "/api/v1/nodes/edge/firewall-rules";
            let (_, body) = call(&s, Method::POST, path, Some(body)).await;
            assert_eq!(body["data"]["result"]["outcome"], "waiting", "{body}");
            body["data"]["input"]["rule_id"].as_i64().unwrap()
        };
        let untouched = async |why: &str| {
            assert_eq!(kept_profile().await.0, before.0, "{why}");
            assert_eq!(remote.lock().unwrap().rules, chain, "{why}");
            let node = db::get_node("edge").await.unwrap().unwrap();
            assert_eq!(node.firewall.switch, None, "{why}");
            let runs = agent.runs();
            let sent = runs
                .iter()
                .filter(|run| run.kind == orbit_proto::action::FIREWALL_UFW_RETIRE);
            sent.count()
        };
        // The profile is sound now, and would not be with this allow in force.
        let ssh = allow("22", "198.51.100.0/24").await;
        agent.firewall("edge", |f| {
            f.ufw_rules = vec!["9000/tcp ALLOW IN Anywhere".into()]
        });
        let (status, refused) = call(&s, Method::POST, RETIRE, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(
            code(&refused),
            "upcloud.unsafe",
            "before anybody accepts rules"
        );
        agent.firewall("edge", |f| f.ufw_rules.clear());
        assert_eq!(retires(&s).await.unwrap_err(), "upcloud.unsafe");
        assert_eq!(untouched("a candidate that is not sound").await, 0);
        db::firewall::delete(ssh).await.unwrap();
        // It is not sound now: the provider lists another server.
        let server = remote.lock().unwrap().server.clone();
        remote.lock().unwrap().server["networking"] = json!({});
        let (_, refused) = call(&s, Method::POST, RETIRE, None).await;
        assert_eq!(code(&refused), "upcloud.identity", "{refused}");
        assert_eq!(untouched("a profile that is not sound").await, 0);
        remote.lock().unwrap().server = server;

        // Nobody selects another profile past the check, from the request on.
        let review = preview(&s).await;
        let kind = orbit_hub_core::operations::kinds::firewall::UFW_RETIRE;
        let queued = orbit_hub_core::operations::record_waiting("edge", kind, json!({}));
        let mut queued = queued.await.unwrap();
        let refused = select(&s, &review, true).await;
        assert_eq!(code(&refused), "upcloud.host", "{refused}");
        assert!(refused.to_string().contains("retirement"), "{refused}");
        assert_eq!(kept_profile().await.1, before.1);
        orbit_hub_core::operations::conclude(&mut queued, Err("synthetic".into()));
        db::finish_operation(&queued).await.unwrap();

        let scoped = allow("8096", "198.51.100.0/24").await;
        let anyone = allow("8097", "any").await;
        agent.firewall("edge", |f| {
            f.undoes = Some(("firewall.unconfirmed", "no answer"))
        });
        assert_eq!(retires(&s).await.unwrap_err(), "firewall.unconfirmed");
        assert_eq!(untouched("an undo").await, 1);
        // The answer to an undo is lost, and the Hub starts again.
        let held = || agent.firewall("edge", |f| f.applied());
        let settled = durable().await;
        let waits = |id| (id, "provisioning".to_owned(), true, Some(false));
        assert_eq!(settled.rules, [waits(scoped), waits(anyone)]);
        assert_eq!((&settled.mode, settled.reserved), (&json!("coexist"), None));
        let former = settled.confirmed.unwrap();
        let op = stops_during_a_retirement(&s).await;
        let open = durable().await;
        let (began, aborted) = open.reserved.unwrap();
        assert_eq!((began, aborted.revision), (former, settled.highest + 1));
        assert_eq!(
            open,
            Durable {
                reserved: Some((former, aborted)),
                highest: aborted.revision,
                ..settled.clone()
            },
            "only the reservation is new"
        );
        assert_eq!(held(), Some(former), "the node went back");
        let again = resumes_after_a_restart(&s, op).await;
        assert_eq!(again.unwrap_err(), "firewall.unconfirmed");
        assert_eq!(
            durable().await,
            Durable {
                highest: aborted.revision,
                ..settled
            },
            "what was confirmed stays, and the number is taken"
        );
        assert!(!db::firewall::issued("edge", aborted).await.unwrap());
        assert_eq!(untouched("an undo that a new Hub hears of").await, 2);
        assert_eq!(kept_profile().await.1, before.1, "the selection stays");
        for id in [scoped, anyone] {
            let rule = db::firewall::get("edge", id).await.unwrap().unwrap();
            assert!(rule.waiting && rule.held == Some(false));
        }

        // A profile that cannot be written keeps every other record from changing, and the Operation open, until it can.
        agent.firewall("edge", |f| f.undoes = None);
        agent.hold_kind(orbit_proto::action::FIREWALL_UFW_RETIRE);
        let settles = async {
            agent.wait_for_held_receipt().await;
            agent.hold(false);
            let row = db::get_node("edge").await.unwrap().unwrap().firewall;
            let candidate = row.switch.clone().unwrap().candidate.applied;
            assert_ne!(row.wanted, Some(candidate));
            assert_eq!(
                candidate.revision,
                aborted.revision + 1,
                "an aborted number never comes again"
            );
            let set = async |profile: String| {
                let update = db::sql("UPDATE upcloud_firewalls SET profile = ?1").unwrap();
                update.bind(profile).statement().await.unwrap();
            };
            let sound = db::sql("SELECT profile FROM upcloud_firewalls").unwrap();
            let sound: String = sound.scalar().await.unwrap().unwrap();
            set("{}".into()).await;
            let runs = agent.runs();
            let order = runs
                .iter()
                .rfind(|run| run.kind == orbit_proto::action::FIREWALL_UFW_RETIRE);
            assert!(s.bus.release_order(&order.unwrap().order));
            // The job has the answer and gives its turn back.
            let failed = orbit_hub_core::firewall::snapshot::deliver(&s, "edge").await;
            assert_eq!(failed.unwrap_err().message(), "database error");
            let now = db::get_node("edge").await.unwrap().unwrap().firewall;
            assert_eq!((now.wanted, now.switch.is_some()), (row.wanted, true));
            let rule = db::firewall::get("edge", scoped).await.unwrap().unwrap();
            assert!(rule.waiting, "nothing of it is recorded alone");
            assert!(db::firewall::retiring("edge").await.unwrap());
            set(sound).await;
            orbit_hub_core::firewall::snapshot::deliver(&s, "edge")
                .await
                .unwrap();
            candidate
        };
        let (ended, candidate) = tokio::join!(retires(&s), settles);
        let ended = ended.unwrap();
        assert_eq!(ended["revision"], candidate.revision);
        let recorded = durable().await;
        assert_eq!(
            (recorded.confirmed, recorded.reserved),
            (Some(candidate), None)
        );
        assert_eq!(
            (&ended["mode"], &ended["access"]),
            (&json!("enforce"), &json!("legacy"))
        );
        let after = kept_profile().await;
        assert_eq!(after.0, "enforce");
        assert_ne!(
            after.1, before.1,
            "a check of the former selection writes nothing more"
        );
        for id in [scoped, anyone] {
            let rule = db::firewall::get("edge", id).await.unwrap().unwrap();
            assert_eq!(
                (rule.status.as_str(), rule.waiting, rule.held),
                ("active", false, Some(true))
            );
        }
        // With the node's next report the provider follows: the scoped allow by itself, the open one once somebody approves it.
        edge_reports(&s).await;
        for _ in 0..50 {
            tick().await;
            if kept_profile().await.2 == "configuration_matches" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let show = call(&s, Method::GET, NODE, None).await.1;
        let selection = &show["data"]["selection"];
        assert_eq!(selection["status"], "configuration_matches", "{show}");
        assert_eq!(selection["pending_allow_ids"], json!([anyone]));
        let rules = remote.lock().unwrap().rules.clone();
        let opens = |port: &str| {
            rules
                .iter()
                .any(|rule| rule["destination_port_start"] == port)
        };
        assert!(opens("8096") && !opens("8097") && !opens("22"), "{rules:?}");

        // The same end when a new Hub hears of it: the node, its rules and the profile as they were before, and one more try.
        for id in [scoped, anyone] {
            db::firewall::wait(id, Utc::now()).await.unwrap();
        }
        db::sql("UPDATE firewall_rules SET held = 0")
            .unwrap()
            .statement()
            .await
            .unwrap();
        agent.firewall("edge", |f| f.coexists = true);
        orbit_hub_core::firewall::snapshot::deliver(&s, "edge")
            .await
            .unwrap();
        edge_reports(&s).await;
        db::sql("UPDATE upcloud_firewalls SET profile = json_set(profile, '$.mode', 'coexist')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let settled = durable().await;
        assert_eq!(settled.rules, [waits(scoped), waits(anyone)]);
        assert_eq!((&settled.mode, settled.reserved), (&json!("coexist"), None));
        let former = settled.confirmed.unwrap();
        assert_eq!(held(), Some(former));
        let op = stops_during_a_retirement(&s).await;
        let open = durable().await;
        let (began, candidate) = open.reserved.unwrap();
        assert_eq!((began, candidate.revision), (former, settled.highest + 1));
        assert_eq!(
            open,
            Durable {
                reserved: Some((former, candidate)),
                highest: candidate.revision,
                ..settled.clone()
            },
            "the node kept it, and the records say nothing of that yet"
        );
        assert_eq!(held(), Some(candidate));
        let ended = resumes_after_a_restart(&s, op).await.unwrap();
        assert_eq!(
            ended,
            json!({"mode": "enforce", "access": "legacy", "revision": candidate.revision})
        );
        let now = durable().await;
        assert_ne!(now.selection, settled.selection);
        let is_active = |id| (id, "active".to_owned(), false, Some(true));
        assert_eq!(
            now,
            Durable {
                confirmed: Some(candidate),
                reserved: None,
                highest: candidate.revision,
                mode: json!("enforce"),
                selection: now.selection.clone(),
                rules: vec![is_active(scoped), is_active(anyone)],
            }
        );
    });
    tokio::select! {
        result=axum::serve(listener,simulator(remote.clone())).into_future()=>panic!("simulator stopped: {result:?}"),
        ()=with_test_server(addr, retired)=>{}
    }
}
