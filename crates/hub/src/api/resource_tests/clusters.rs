use std::future::ready;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use serde_json::{Value, json};

use crate::{
    api::tests::{HubRequests, TestState, call, state},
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
async fn cluster_tools_dispatch_through_hub_access_and_openapi(app: Application) {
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
        12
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
                        | "cluster-mode-set"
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
        ("cluster-mode-set", "mode"),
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

/// What a candidate Router's client-facing address answers to a TLS probe.
#[derive(Clone, Copy, Debug)]
enum Listener {
    /// Presents a Fleet Root CA leaf certificate for the probed name.
    Serves,
    /// Accepts the connection but presents a certificate for another identity.
    WrongIdentity,
    /// Nothing answers before the probe's deadline.
    Unavailable,
    /// Nothing listens on this port.
    Closed,
}

/// Keep probe faults local to the test Hub. Concurrent Clusters can use the same Router addresses.
type Listeners = std::sync::Arc<std::sync::Mutex<Vec<(&'static str, &'static str, Listener)>>>;

/// What the test Hub's fleet refuses: `<node>` every Cluster configuration and every zone sent in `dns.converge`,
/// `clear <node>` only dropping a Cluster configuration, `lan <node>` every Cluster LAN firewall rule, `dns` every zone,
/// `dns lost` only its answer: the holder applied the zone, and `dns lost once` refuses the later ones.
#[derive(Clone, Default)]
struct Refuses(std::sync::Arc<std::sync::Mutex<Option<&'static str>>>);

impl Refuses {
    fn set(&self, what: Option<&'static str>) {
        *self.0.lock().unwrap() = what;
    }

    /// Whether the holder applies the zone and its answer is lost. After `dns lost once` it refuses every other one.
    fn loses(&self) -> bool {
        let mut refused = self.0.lock().unwrap();
        let once = *refused == Some("dns lost once");
        if once {
            *refused = Some("dns");
        }
        once || *refused == Some("dns lost")
    }

    fn refuses(&self, node: &str, kind: &str, params: &Value) -> bool {
        use orbit_proto::action;
        let refused = self.0.lock().unwrap();
        let Some(what) = *refused else {
            return false;
        };
        match kind {
            action::DNS_CONVERGE => {
                what == node || ["dns", "dns lost", "dns lost once"].contains(&what)
            }
            action::VPN_CONVERGE => {
                ["dns", "dns lost", "dns lost once"].contains(&what) && params["dns"].is_object()
            }
            action::CLUSTER_CADDY_CONFIGURE => {
                what == node
                    || params["config"].is_null() && what.strip_prefix("clear ") == Some(node)
            }
            action::FIREWALL_APPLY => what.strip_prefix("lan ") == Some(node),
            _ => false,
        }
    }
}

/// The zone that the `dns` holder serves: what it applied last, whether or not the Hub got its answer.
#[derive(Clone, Default)]
struct HeldZone(std::sync::Arc<std::sync::Mutex<Value>>);

impl HeldZone {
    /// The address it answers for `name`, by the record or by the Cluster suffix.
    fn answer(&self, name: &str) -> Option<String> {
        let zone = self.0.lock().unwrap();
        let suffix = name.rsplit_once('.').unwrap().1;
        let answer = zone["records"][name].as_str();
        let answer = answer.or(zone["suffixes"][suffix].as_str());
        answer.map(str::to_owned)
    }
}

/// The Caddy of each node: the state it keeps, and every configuration it applied, in order. An order that a test refuses changes
/// nothing.
#[derive(Clone, Default)]
struct Caddies(std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<String, Kept>>>);

/// What one Caddy keeps, and what it applied.
type Kept = (orbit_caddy::State, Vec<Value>);

impl Caddies {
    /// The upstream of the proxy for `domain` that `node` has.
    fn proxy(&self, node: &str, domain: &str) -> Option<String> {
        let nodes = self.0.lock().unwrap();
        let mut proxies = nodes[node].0.clusters.values().flat_map(|c| &c.proxies);
        let proxy = proxies.find(|proxy| proxy.domain == domain);
        proxy.map(|proxy| proxy.upstream.clone())
    }

    fn take(&self, node: &str, kind: &str, params: &Value) {
        use orbit_proto::action;

        let mut nodes = self.0.lock().unwrap();
        let (state, applied) = nodes.entry(node.to_owned()).or_default();
        let sites = || -> Vec<orbit_caddy::Site> {
            serde_json::from_value(params["sites"].clone()).unwrap()
        };
        match kind {
            action::CLUSTER_CADDY_CONFIGURE => {
                let input: orbit_proto::cluster::Configure =
                    serde_json::from_value(params.clone()).unwrap();
                match input.config {
                    Some(config) => state.clusters.insert(input.cluster_id, config),
                    None => state.clusters.remove(&input.cluster_id),
                };
            }
            action::ROUTE_CADDY_CONVERGE => {
                let keep: Vec<i64> = serde_json::from_value(params["keep"].clone()).unwrap();
                state.sites.retain(|id, _| keep.contains(id));
                state
                    .sites
                    .extend(sites().into_iter().map(|site| (site.id, site)));
            }
            action::ROUTE_CADDY_SWITCH => {
                let site = state.sites.get_mut(&params["id"].as_i64().unwrap());
                site.unwrap().upstream = Some(params["upstream"].as_str().unwrap().to_owned());
            }
            _ => return,
        }
        let base = orbit_caddy::Base {
            admin_socket: "/run/test/admin.sock".into(),
            storage: "/var/lib/test".into(),
            http_port: 80,
            https_port: 443,
            varnish_port: 6081,
            varnish_origin_port: 6082,
            authority: None,
            root_sha256: None,
        };
        applied.push(json!(orbit_caddy::build::config(&base, state)));
    }

    /// The site of Route `id` in each configuration that `node` applied, the latest last. None where it has none.
    fn site(&self, node: &str, id: i64) -> Vec<Option<Value>> {
        let nodes = self.0.lock().unwrap();
        let name = json!(format!("route-{id}"));
        let applied = nodes[node].1.iter();
        let find = |config: &Value| {
            let routes = config["apps"]["http"]["servers"]["orbit"]["routes"].as_array()?;
            routes.iter().find(|route| route["@id"] == name).cloned()
        };
        applied.map(find).collect()
    }

    /// What [`Self::site`] dials.
    fn dials(&self, node: &str, id: i64) -> Vec<Option<String>> {
        let dial = |site: Value| values_of(&site, "dial")[0].as_str().unwrap().to_owned();
        self.site(node, id)
            .into_iter()
            .map(|site| site.map(dial))
            .collect()
    }

    /// Whose forwarded headers `node` believes now.
    fn trusted(&self, node: &str) -> Vec<String> {
        let nodes = self.0.lock().unwrap();
        let config = nodes[node].1.last().unwrap();
        let trusted = &config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"]["ranges"];
        serde_json::from_value(trusted.clone()).unwrap_or_default()
    }

    /// Whom [`Self::site`] admits. No address at all is everyone.
    fn admits(&self, node: &str, id: i64) -> Vec<Option<Vec<String>>> {
        let ranges = |site: Value| -> Vec<String> {
            let rules = values_of(&site, "remote_ip").into_iter();
            rules
                .flat_map(|rule| {
                    serde_json::from_value::<Vec<String>>(rule["ranges"].clone()).unwrap()
                })
                .filter(|range| !["127.0.0.0/8", "::1"].contains(&range.as_str()))
                .collect()
        };
        self.site(node, id)
            .into_iter()
            .map(|site| site.map(ranges))
            .collect()
    }
}

/// Every value named `key` in `value`, at any depth.
fn values_of(value: &Value, key: &str) -> Vec<Value> {
    match value {
        Value::Object(fields) => fields
            .iter()
            .flat_map(|(name, value)| {
                let own = (name == key).then(|| value.clone());
                own.into_iter().chain(values_of(value, key))
            })
            .collect(),
        Value::Array(items) => items.iter().flat_map(|item| values_of(item, key)).collect(),
        _ => Vec::new(),
    }
}

/// The LAN sources `mmail`'s firewall admits to its Caddy. The member only holds `mail-dev`, which opens no port.
type LanDoor = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// The sources of a Cluster LAN firewall order that reach the node's HTTPS port.
fn https_sources(params: &Value) -> Vec<String> {
    let allows = params["snapshot"]["cluster_lan"].as_array().unwrap();
    allows
        .iter()
        .filter(|allow| allow["protocol"] == "tcp" && allow["port"] == 443)
        .map(|allow| allow["source"].as_str().unwrap().to_owned())
        .collect()
}

/// Whether `router` probes `mmail` over the LAN while that member's firewall is closed to it.
fn hits_closed_door(door: &LanDoor, router: &str, probes: &[Value]) -> bool {
    let source = match router {
        "mrouter" => "192.168.6.10",
        "mmember" => "192.168.6.11",
        _ => return false,
    };
    let over_lan = probes
        .iter()
        .any(|probe| probe["address"] == "192.168.6.12:443");
    over_lan && !door.lock().unwrap().iter().any(|open| open == source)
}
/// The hub refuses the next DNS answer naming this Router address once.
static REFUSE_DNS_FOR: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

/// The candidate's answer to one probe batch, matched on each probe's exact address.
fn probe_listeners(
    listeners: &Listeners,
    node: &str,
    probes: &[Value],
) -> Option<Result<Value, orbit_proto::ActionError>> {
    let listeners = listeners.lock().unwrap();
    let own: Vec<_> = listeners.iter().filter(|(n, ..)| *n == node).collect();
    if own.is_empty() {
        return None;
    }
    // The candidate's own addresses: a probe there must meet one of its listeners. Member upstreams always answer.
    let ips: Vec<_> = own
        .iter()
        .map(|(_, address, _)| address.rsplit_once(':').unwrap().0)
        .collect();
    for probe in probes {
        let domain = probe["domain"].as_str().unwrap();
        let address = probe["address"].as_str().unwrap();
        let ip = address.rsplit_once(':').unwrap().0;
        if !ips.contains(&ip) {
            continue;
        }
        let why = match own.iter().find(|(_, a, _)| *a == address) {
            Some((.., Listener::Serves)) => continue,
            Some((.., Listener::WrongIdentity)) => {
                "invalid peer certificate: certificate not valid for name"
            }
            Some((.., Listener::Unavailable)) => "timed out",
            Some((.., Listener::Closed)) | None => "Connection refused (os error 111)",
        };
        return Some(Err(orbit_proto::ActionError::coded(
            "route.probe_failed",
            format_args!("{domain} at {address}: {why}"),
        )));
    }
    Some(Ok(probe_report(node, probes)))
}
/// Nodes whose Orbit Agent predates the direct-client capability: its probe answer omits `direct_client_policy`.
static LEGACY_AGENTS: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
/// The hub refuses the next DNS answer naming one of these domains at its owner's WireGuard address, once each.
static REFUSE_DIRECT_DNS: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

/// Whether the hub refuses `dns` once: it answers a listed domain with its owner's WireGuard address.
fn refuses_direct_dns(dns: &Value) -> bool {
    let mut refused = REFUSE_DIRECT_DNS.lock().unwrap();
    let Some(at) = refused
        .iter()
        .position(|domain| dns["records"][*domain] == "10.44.0.11")
    else {
        return false;
    };
    refused.remove(at);
    true
}

/// An Orbit Agent's `route.cluster_probe` answer, with the direct-client capability unless it is a legacy one.
fn probe_report(node: &str, probes: &[Value]) -> Value {
    if LEGACY_AGENTS.lock().unwrap().contains(&node) {
        json!({"probed": probes.len()})
    } else {
        json!({"probed": probes.len(), "direct_client_policy": true})
    }
}

/// Serializes the live LAN change tests: they share the fault switches below.
static LAN_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The Router's next probe of this member upstream (`address:port`) fails once.
static REFUSE_UPSTREAM: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

fn refuses_upstream(probes: &[Value]) -> bool {
    let mut refused = REFUSE_UPSTREAM.lock().unwrap();
    let hit = refused.is_some_and(|upstream| probes.iter().any(|p| p["address"] == upstream));
    hit && refused.take().is_some()
}

/// The Router's next Caddy configure containing this proxy upstream (`address:port`) fails once.
static REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM: std::sync::Mutex<Option<&'static str>> =
    std::sync::Mutex::new(None);

fn refuses_router_configure(config: &Value) -> bool {
    let mut refused = REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap();
    let hit = refused.is_some_and(|target| {
        config["proxies"]
            .as_array()
            .is_some_and(|proxies| proxies.iter().any(|p| p["upstream"] == target))
    });
    hit && refused.take().is_some()
}

/// While set, the hub refuses every `vpn.converge` that names a peer at this address.
static REFUSE_HUB_PEER: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

fn refuses_hub_peer(params: &Value) -> bool {
    REFUSE_HUB_PEER.lock().unwrap().is_some_and(|address| {
        params["peers"]
            .as_array()
            .is_some_and(|peers| peers.iter().any(|p| p["address"] == address))
    })
}

/// A Route owner refuses its next Cluster configuration admitting exactly this many Router sources, once.
static REFUSE_MEMBER_SOURCES: std::sync::Mutex<Option<(&'static str, usize)>> =
    std::sync::Mutex::new(None);

fn refuses_member_sources(node: &str, config: &Value) -> bool {
    let mut refused = REFUSE_MEMBER_SOURCES.lock().unwrap();
    let hit = refused.is_some_and(|(owner, count)| {
        owner == node
            && config["member_sources"]
                .as_array()
                .is_some_and(|sources| sources.len() == count)
    });
    hit && refused.take().is_some()
}

/// Identity revocations of each node, and whether the next ones fail. Only the live WireGuard tests read them.
static REVOCATIONS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
static FAIL_REVOKE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct CountingRevoke;

impl crate::access::AccessRemovalHook for CountingRevoke {
    fn removed<'a>(&'a self, _: &'a str, _: &'a str) -> crate::access::HookFuture<'a> {
        Box::pin(ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        _: &'a crate::AppState,
        node: &'a str,
        _: crate::access::Revocation<'a>,
    ) -> crate::access::RevokeFuture<'a> {
        REVOCATIONS.lock().unwrap().push(node.to_owned());
        Box::pin(ready(
            if FAIL_REVOKE.load(std::sync::atomic::Ordering::SeqCst) {
                Err(vec![crate::access::RevokeFailure::new(
                    crate::access::RevokeTargetKind::Nats,
                    node,
                    None,
                    crate::access::RevokeFailureCode::Unreachable,
                )])
            } else {
                Ok(())
            },
        ))
    }
}

fn revocations(node: &str) -> usize {
    REVOCATIONS
        .lock()
        .unwrap()
        .iter()
        .filter(|n| *n == node)
        .count()
}

/// Nodes whose agent never answers again. Only `dead_routers_never_wedge_the_cluster` names its own nodes here.
static DEAD: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

fn router_agent() -> Application {
    use crate::bus::{Bus, fake::Agent};
    use orbit_proto::action;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let listeners = Listeners::default();
    let fixture = listeners.clone();
    let refuses = Refuses::default();
    let refuses_fixture = refuses.clone();
    let caddies = Caddies::default();
    let caddies_fixture = caddies.clone();
    let zone = HeldZone::default();
    let zone_fixture = zone.clone();
    crate::app::testing_builder(move |state| {
        let listeners = listeners.clone();
        let refuses = refuses.clone();
        let caddies = caddies.clone();
        let zone = zone.clone();
        let lost = refuses.clone();
        let door = LanDoor::default();
        let fail_join = AtomicBool::new(true);
        let fail_detach = AtomicBool::new(true);
        let answers = move |node: &str, kind: &str, params: &Value| match kind {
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
            action::VPN_CONVERGE
                if params["dns"]["suffixes"]["prod"]
                    .as_str()
                    .is_some_and(|address| {
                        let mut refused = REFUSE_DNS_FOR.lock().unwrap();
                        *refused == Some(address) && refused.take().is_some()
                    }) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "vpn.apply_failed",
                    "test refused DNS",
                ))
            }
            _ if refuses.refuses(node, kind, params) => Err(orbit_proto::ActionError::coded(
                "test.refused",
                "test refused the order",
            )),
            action::FIREWALL_APPLY if node == "mmail" => {
                *door.lock().unwrap() = https_sources(params);
                Ok(json!({"changed": true}))
            }
            action::DNS_CONVERGE => Ok(json!({
                "digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap()
            })),
            action::NODE_WIREGUARD_CONVERGE if node == "mmail" => {
                Ok(json!({"public_key": MAIL_KEY}))
            }
            action::CLUSTER_CADDY_CONFIGURE if refuses_member_sources(node, &params["config"]) => {
                Err(orbit_proto::ActionError::coded(
                    "caddy.apply_failed",
                    "test refused member Caddy configure",
                ))
            }
            action::VPN_CONVERGE if refuses_hub_peer(params) => Err(
                orbit_proto::ActionError::coded("vpn.apply_failed", "test hub refused the peer"),
            ),
            action::VPN_CONVERGE if refuses_direct_dns(&params["dns"]) => Err(
                orbit_proto::ActionError::coded("vpn.apply_failed", "test refused DNS"),
            ),
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            action::CLUSTER_CADDY_CONFIGURE
                if node == "router" && refuses_router_configure(&params["config"]) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "caddy.apply_failed",
                    "test refused Router Caddy configure",
                ))
            }
            action::CLUSTER_ROUTER_PROBE => {
                let probes = params["probes"].as_array().unwrap();
                if let Some(answer) = probe_listeners(&listeners, node, probes) {
                    return answer;
                }
                if refuses_upstream(probes) || hits_closed_door(&door, node, probes) {
                    return Err(orbit_proto::ActionError::coded(
                        "route.probe_failed",
                        "test upstream refused TLS",
                    ));
                }
                let probes_at = |domain: &str, address: &str| {
                    probes
                        .iter()
                        .any(|probe| probe["domain"] == domain && probe["address"] == address)
                };
                // Each fault fires at the Router's client-facing WireGuard listener, never its loopback.
                if (probes_at("shop.prod", "10.44.0.11:443")
                    && FAIL_PROBE.swap(false, Ordering::SeqCst))
                    || (probes_at("join.orbit", "10.44.0.10:443")
                        && fail_join.swap(false, Ordering::SeqCst))
                {
                    Err(orbit_proto::ActionError::coded(
                        "route.probe_failed",
                        "test refused TLS",
                    ))
                } else {
                    Ok(probe_report(node, probes))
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
        };
        let agent = Agent::new_with_node(move |node, kind, params| {
            let answer = answers(node, kind, params);
            if answer.is_ok() {
                caddies.take(node, kind, params);
            }
            let sent = match kind {
                action::DNS_CONVERGE => &params["zone"],
                action::VPN_CONVERGE => &params["dns"],
                _ => &Value::Null,
            };
            if sent.is_object() && (answer.is_ok() || lost.loses()) {
                *zone.0.lock().unwrap() = sent.clone();
            }
            answer
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
        Arc::make_mut(&mut state.access_hooks).insert(0, Arc::new(CountingRevoke));
    })
    .with_services(move |services| {
        services.instance(fixture);
        services.instance(refuses_fixture);
        services.instance(caddies_fixture);
        services.instance(zone_fixture);
    })
    .create()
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
        if role == "vpn" {
            db::set_role(name, "dns", "active", now).await.unwrap();
        }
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
        if role == "vpn" {
            db::set_role(name, "dns", "active", now).await.unwrap();
        }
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
    let cert = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.key");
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
    assert_eq!(sources(&steps[0].params["config"]), ["10.44.0.0/24"]);
    assert_eq!(steps[1].kind, action::VPN_CONVERGE);
    assert_eq!(steps[1].params["dns"]["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(steps[1].params["dns"]["overrides"], json!({}));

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
            // What the failed detach still owes: the Router's answer, each owner's rule and the Router's configuration.
            ("vpn", action::VPN_CONVERGE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("vpn", action::VPN_CONVERGE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    let (owed, steps) = steps.split_at(4);
    assert_eq!(
        member_sources(&owed[2].params["config"]),
        ["10.44.0.10", "192.168.6.10"]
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
    db::set_role("vpn", "dns", "active", now).await.unwrap();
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
    let cert = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.key");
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
                action::PKI_RENEW | action::NODE_WIREGUARD_CONVERGE | action::FIREWALL_APPLY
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
            // The members let go of the old Router only once that dropped its proxies.
            ("a", action::CLUSTER_CADDY_CONFIGURE),
            ("member", action::CLUSTER_CADDY_CONFIGURE),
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
    assert_eq!(
        probe_targets(steps[3]),
        [
            ("a-site.prod", "192.168.6.10:443"),
            ("a-site.prod", "10.44.0.11:443"),
            ("shop.prod", "192.168.6.12:443"),
            ("shop.prod", "10.44.0.11:443"),
        ]
    );
    assert_eq!(steps[4].params["dns"]["suffixes"]["prod"], "10.44.0.11");
    assert_eq!(steps[4].params["dns"]["overrides"], json!({}));
    assert_eq!(
        steps[6].params["config"]["member_sources"],
        json!(["10.44.0.11", "192.168.6.11"])
    );
    assert_eq!(steps[5].params["config"]["proxies"], json!([]));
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

/// Each probe's `(domain, address)` in one `cluster.router_probe` order.
fn probe_targets(run: &crate::bus::fake::Run) -> Vec<(&str, &str)> {
    run.params["probes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|probe| {
            (
                probe["domain"].as_str().unwrap(),
                probe["address"].as_str().unwrap(),
            )
        })
        .collect()
}

#[laravel::test(app = router_agent)]
async fn router_set_requires_the_candidate_on_client_facing_port_443(app: Application) {
    use orbit_proto::action;

    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, wg, lan, https) in [
        ("vpn", "10.44.0.1", None, None),
        ("origin", "10.44.0.30", Some("192.168.6.30"), None),
        // The candidate's own Caddy listens on an overridden port; clients still need port 443.
        ("edge", "10.44.0.31", Some("192.168.6.31"), Some(8444)),
        ("upstream", "10.44.0.32", Some("192.168.6.32"), Some(8445)),
    ] {
        node(name, lan).await;
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::node_settings::set_settings(
            name,
            &orbit_proto::RoleSettings {
                caddy_https_port: https,
                ..Default::default()
            },
        )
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
    db::set_role("vpn", "dns", "active", now).await.unwrap();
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
    let cert = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.key");
    crate::pki::import(cert, key, false).await.unwrap();
    create(&s, json!({"name": "Production", "tld": "prod"})).await;
    for member in ["origin", "edge", "upstream"] {
        clusters::add_member(1, member, now).await.unwrap();
    }
    for (method, url, kind) in [
        (Method::POST, "/api/v1/vpn/converge", "vpn.converge"),
        (
            Method::PUT,
            "/api/v1/clusters/1/router/origin",
            "cluster.router_set",
        ),
    ] {
        let op = router_operation(&s, method, url, None, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    db::set_role("upstream", "app-prod", "active", now)
        .await
        .unwrap();
    private_route(&s, "upstream", "api.prod").await;
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        "cluster.activate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");

    let candidate = "/api/v1/clusters/1/router/edge";
    let expected_probes = [
        ("api.prod", "192.168.6.32:8445"),
        ("api.prod", "10.44.0.31:443"),
    ];
    // Every refused cutover leaves the prior Router serving, selected and published.
    let assert_prior_router_kept = async |before: usize| {
        let cluster = clusters::get(1).await.unwrap().unwrap();
        assert_eq!(cluster.active_router(), Some("origin"));
        assert!(cluster.retiring_router.is_none());
        let answer = db::vpn::cluster_answers().await.unwrap().remove(0);
        assert_eq!(answer.router_address.to_string(), "10.44.0.30");
        let runs = agent.runs();
        let configured = |node: &str| {
            runs[before..]
                .iter()
                .rev()
                .find(|run| run.node == node && run.kind == action::CLUSTER_CADDY_CONFIGURE)
                .unwrap()
                .params["config"]
                .clone()
        };
        assert!(configured("edge").is_null());
        assert_eq!(
            configured("upstream")["member_sources"],
            json!(["10.44.0.30", "192.168.6.30"])
        );
        assert!(
            runs[before..]
                .iter()
                .all(|run| run.node != "origin" || run.kind == action::PKI_RENEW),
            "the prior Router keeps its sites"
        );
    };

    for (faults, why) in [
        (
            // router-loopback-only-8444: Caddy answers only on 127.0.0.1:8444, never on a client-facing 443.
            vec![
                ("edge", "127.0.0.1:8444", Listener::Serves),
                ("edge", "10.44.0.31:8444", Listener::Closed),
            ],
            "api.prod at 10.44.0.31:443: Connection refused (os error 111)",
        ),
        (
            vec![("edge", "10.44.0.31:443", Listener::WrongIdentity)],
            "api.prod at 10.44.0.31:443: invalid peer certificate: certificate not valid for name",
        ),
        (
            vec![("edge", "10.44.0.31:443", Listener::Unavailable)],
            "api.prod at 10.44.0.31:443: timed out",
        ),
    ] {
        *listeners.lock().unwrap() = faults;
        let before = agent.runs().len();
        let refused =
            router_operation(&s, Method::PUT, candidate, None, "cluster.router_set").await;
        assert_eq!(refused["status"], "failed", "{refused}");
        assert_eq!(refused["error_code"], "route.probe_failed", "{refused}");
        assert!(
            refused["error"].as_str().unwrap().contains(why),
            "{why}: {refused}"
        );
        let runs = agent.runs();
        let probes: Vec<_> = runs[before..]
            .iter()
            .filter(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
            .collect();
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].node, "edge");
        assert_eq!(probe_targets(probes[0]), expected_probes);
        assert!(
            runs[before..]
                .iter()
                .all(|run| run.kind != action::VPN_CONVERGE)
        );
        assert_prior_router_kept(before).await;
    }

    // Probes pass, then the hub refuses the new answers: the switch is rejected and the prior answers stay.
    *listeners.lock().unwrap() = vec![
        ("edge", "10.44.0.31:443", Listener::Serves),
        ("edge", "192.168.6.31:443", Listener::Unavailable),
    ];
    *REFUSE_DNS_FOR.lock().unwrap() = Some("10.44.0.31");
    let before = agent.runs().len();
    let refused = router_operation(&s, Method::PUT, candidate, None, "cluster.router_set").await;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error_code"], "vpn.apply_failed", "{refused}");
    assert!(REFUSE_DNS_FOR.lock().unwrap().is_none());
    let hub: Vec<_> = agent.runs()[before..]
        .iter()
        .filter(|run| run.kind == action::VPN_CONVERGE)
        .map(|run| run.params["dns"]["suffixes"]["prod"].clone())
        .collect();
    // The hub has to confirm the prior answers as well: a lost answer would look the same.
    assert_eq!(hub, [json!("10.44.0.31"), json!("10.44.0.30")]);
    assert_prior_router_kept(before).await;

    // A candidate serving the Cluster's names on port 443 takes over; the member keeps its own upstream port.
    let before = agent.runs().len();
    let moved = router_operation(&s, Method::PUT, candidate, None, "cluster.router_set").await;
    assert_eq!(moved["status"], "succeeded", "{moved}");
    let runs = agent.runs();
    let steps: Vec<_> = runs[before..]
        .iter()
        .filter(|run| {
            !matches!(
                run.kind.as_str(),
                action::PKI_RENEW | action::NODE_WIREGUARD_CONVERGE | action::FIREWALL_APPLY
            )
        })
        .collect();
    assert_eq!(
        steps
            .iter()
            .map(|run| (run.node.as_str(), run.kind.as_str()))
            .collect::<Vec<_>>(),
        [
            ("edge", action::CLUSTER_ROUTER_PREPARE),
            ("upstream", action::CLUSTER_CADDY_CONFIGURE),
            ("edge", action::CLUSTER_CADDY_CONFIGURE),
            ("edge", action::CLUSTER_ROUTER_PROBE),
            ("vpn", action::VPN_CONVERGE),
            // The member lets go of the old Router only once that dropped its proxies.
            ("origin", action::CLUSTER_CADDY_CONFIGURE),
            ("upstream", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    assert_eq!(
        steps[2].params["config"]["proxies"],
        json!([{"domain": "api.prod", "upstream": "192.168.6.32:8445"}])
    );
    assert_eq!(probe_targets(steps[3]), expected_probes);
    assert_eq!(steps[4].params["dns"]["suffixes"]["prod"], "10.44.0.31");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("edge"));
    assert!(cluster.retiring_router.is_none());
    assert_eq!(
        db::vpn::cluster_answers().await.unwrap()[0]
            .router_address
            .to_string(),
        "10.44.0.31"
    );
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
    db::set_role("vpn", "dns", "active", now).await.unwrap();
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
    let cert = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.key");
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

const MODE: &str = "/api/v1/clusters/1/mode";

/// An active Cluster without a TLD: `mrouter` routes for `mmember`, which serves the private `direct-shop.orbit`.
async fn routed_cluster(s: &TestState, domain: &str) {
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, wg, lan) in [
        ("vpn", "10.44.0.1", None),
        ("mrouter", "10.44.0.10", Some("192.168.6.10")),
        ("mmember", "10.44.0.11", Some("192.168.6.11")),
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
    db::set_role("vpn", "dns", "active", now).await.unwrap();
    db::set_role("mmember", "app-prod", "active", now)
        .await
        .unwrap();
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
    let cert = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.crt");
    let key = include_str!("../../../../hub-core/src/pki_fixtures/throwaway-root.key");
    crate::pki::import(cert, key, false).await.unwrap();
    let hub = router_operation(
        s,
        Method::POST,
        "/api/v1/vpn/converge",
        None,
        "vpn.converge",
    )
    .await;
    assert_eq!(hub["status"], "succeeded", "{hub}");
    assert_eq!(create(s, json!({"name": "Lab"})).await["id"], 1);
    for name in ["mrouter", "mmember"] {
        let path = format!("/api/v1/clusters/1/nodes/{name}");
        assert_eq!(call(s, Method::PUT, &path, None).await.0, StatusCode::OK);
    }
    let op = router_operation(
        s,
        Method::PUT,
        "/api/v1/clusters/1/router/mrouter",
        None,
        "cluster.router_set",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    private_route(s, "mmember", domain).await;
}

async fn activate(s: &TestState) {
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

async fn mode_set(s: &TestState, body: Value) -> Value {
    router_operation(s, Method::PUT, MODE, Some(body), "cluster.mode_set").await
}

async fn zone_answer(s: &TestState) -> Value {
    let (status, vpn) = call(s, Method::GET, "/api/v1/vpn", None).await;
    assert_eq!(status, StatusCode::OK, "{vpn}");
    vpn["data"]["dns"].clone()
}

/// The last Cluster configuration Hub sent `node`.
fn last_config(s: &TestState, node: &str) -> Value {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .rfind(|run| run.node == node && run.kind == orbit_proto::action::CLUSTER_CADDY_CONFIGURE)
        .map(|run| run.params["config"].clone())
        .unwrap()
}

async fn assert_router_mode(s: &TestState, domain: &str) {
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Router);
    assert_eq!(cluster.active_router(), Some("mrouter"));
    assert_eq!(cluster.retiring_router, None);
    assert_eq!(db::vpn::cluster_answers().await.unwrap()[0].names, [domain]);
    assert!(db::vpn::direct_answers().await.unwrap().is_empty());
    assert_eq!(zone_answer(s).await["records"][domain], "10.44.0.10");
    let member = last_config(s, "mmember");
    assert_eq!(
        member["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );
    assert!(member.get("direct_clients").is_none(), "{member}");
}

const INBOX: &str = "mailpit.orbit";
/// The WireGuard key the member `mmail` reports.
const MAIL_KEY: &str = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";

/// `mmail`, a member with a LAN address that serves nothing but the fleet's Mailpit.
async fn mail_member(s: &TestState, cluster: Option<i64>) {
    let now = Utc::now();
    let agent = s.bus.agent().unwrap();
    node("mmail", Some("192.168.6.12")).await;
    db::vpn::set_wireguard_ip("mmail", Some("10.44.0.12".parse().unwrap()))
        .await
        .unwrap();
    db::node_settings::set_wireguard_key("mmail", MAIL_KEY)
        .await
        .unwrap();
    db::record_seal_key("mmail", &agent.seal_key("mmail"))
        .await
        .unwrap();
    crate::presence::test_seen("mmail", "0.1.0", now)
        .await
        .unwrap();
    orbit_hub_core::firewall::fake::announce(s, "mmail");
    db::set_role("mmail", "mail-dev", "active", now)
        .await
        .unwrap();
    if let Some(cluster) = cluster {
        clusters::add_member(cluster, "mmail", now).await.unwrap();
    }
}

type Runs = Vec<crate::bus::fake::Run>;

/// The first private DNS publication in `runs` that answers the inbox at `address`.
fn announced(runs: &Runs, address: &str) -> usize {
    runs.iter()
        .position(|run| {
            run.kind == orbit_proto::action::VPN_CONVERGE
                && run.params["dns"]["records"][INBOX] == address
        })
        .unwrap()
}

/// The Cluster configurations `node` got in `runs`, with their positions.
fn configurations(runs: &Runs, node: &str) -> Vec<(usize, Value)> {
    runs.iter()
        .enumerate()
        .filter(|(_, run)| {
            run.node == node && run.kind == orbit_proto::action::CLUSTER_CADDY_CONFIGURE
        })
        .map(|(at, run)| (at, run.params["config"].clone()))
        .collect()
}

/// What `mmail` holds while both its own address and the Router's may be in use: the Router is trusted to name its
/// visitors, and the inbox admits WireGuard visitors on either path.
fn assert_both_paths(config: &Value) {
    let network = crate::access::WireGuardNetwork::configured().cidr();
    assert_eq!(
        config["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );
    assert_eq!(
        config["direct_clients"],
        json!([{"domain": INBOX, "clients": [network]}])
    );
}

async fn add_mail_dev(s: &TestState) {
    let op = router_operation(
        s,
        Method::POST,
        "/api/v1/nodes/mmember/roles",
        Some(json!({"role": "mail-dev"})),
        "node.role_add",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
}

/// The names `mrouter` proxies, with their upstreams.
fn proxied(s: &TestState) -> Vec<(String, String)> {
    serde_json::from_value::<orbit_proto::cluster::Config>(last_config(s, "mrouter"))
        .unwrap()
        .proxies
        .into_iter()
        .map(|proxy| (proxy.domain, proxy.upstream))
        .collect()
}

fn proxies(s: &TestState, domain: &str) -> bool {
    proxied(s).iter().any(|(name, _)| name == domain)
}

async fn answers(domain: &str) -> bool {
    let answers = db::vpn::cluster_answers().await.unwrap();
    answers[0].names.iter().any(|name| name == domain)
}

/// `mail-dev` on a member of a Router Cluster: the Router serves the inbox like the member's other names, and lets go
/// of it before the Route's row does.
#[laravel::test(app = router_agent)]
async fn the_cluster_router_serves_the_fleet_mailpit_until_mail_dev_goes(app: Application) {
    use orbit_proto::action;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    activate(&s).await;
    add_mail_dev(&s).await;
    let upstream = "192.168.6.11:443".to_owned();
    assert_eq!(
        proxied(&s),
        [
            ("direct-shop.orbit".to_owned(), upstream.clone()),
            (INBOX.to_owned(), upstream)
        ]
    );
    assert!(answers(INBOX).await);
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.10");
    // The holder admits the Router on both of its addresses, and through it only WireGuard visitors (`orbit-caddy`'s `a_cluster_rule_never_widens_a_sites_own_networks`).
    let runs = agent.runs();
    let site = runs
        .iter()
        .rposition(|run| run.node == "mmember" && run.kind == action::ROUTE_CADDY_CONVERGE)
        .unwrap();
    let rule = runs
        .iter()
        .rposition(|run| run.node == "mmember" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .unwrap();
    assert!(site < rule);
    // The site keeps its own networks, so the holder checks the visitors the Router brings.
    let sites = runs[site].params["sites"].as_array().unwrap();
    let inbox = sites.iter().find(|site| site["domain"] == INBOX).unwrap();
    let network = crate::access::WireGuardNetwork::configured().cidr();
    assert_eq!(inbox["clients"], json!([network]));
    assert_eq!(
        runs[rule].params["config"]["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );

    // The Router refuses the withdrawal: the Route stays `removing`, so the retry still finds it.
    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("mrouter"));
    let remove = async || {
        router_operation(
            &s,
            Method::DELETE,
            "/api/v1/nodes/mmember/roles/mail-dev",
            Some(json!({"force": true})),
            "node.role_remove",
        )
        .await
    };
    let op = remove().await;
    assert_eq!(op["status"], "failed", "{op}");
    let route = db::routes::by_domain(INBOX).await.unwrap().unwrap();
    assert_eq!(route.status, "removing");
    assert!(!proxies(&s, INBOX), "sent while the row reads removing");

    refuses.set(None);
    let before = agent.runs().len();
    let op = remove().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(db::routes::by_domain(INBOX).await.unwrap().is_none());
    assert_eq!(proxied(&s).len(), 1);
    assert!(!answers(INBOX).await);
    assert!(zone_answer(&s).await["records"][INBOX].is_null());
    // First the Router gets what it refused, and each owner of an active private Route its rule. The withdrawal then configures
    // the Router alone: the role took the member's Caddy with it (`kept_for` is empty).
    let configured: Vec<_> = agent.runs()[before..]
        .iter()
        .filter(|run| run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .map(|run| run.node.clone())
        .collect();
    assert_eq!(configured, ["mmember", "mrouter", "mrouter"]);
}

/// `mmember`'s own active Mailpit Route from before the fleet one.
async fn own_mailpit_route(domain: &str) {
    let id = db::routes::insert_mailpit(
        &db::routes::NewRoute {
            domain: domain.into(),
            publication: "private".into(),
            node: "mmember".into(),
            instance_id: None,
            web_root: None,
            upstream: Some("http://127.0.0.1:8025".into()),
        },
        Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    db::routes::set_status(id, "active", Utc::now())
        .await
        .unwrap();
}

/// Retiring a node's own Mailpit Route from before the fleet one takes it off the Router, which would otherwise answer
/// `502` for it. A fleet Route the Router does not know yet asks for a converge, and publishing it settles that.
#[laravel::test(app = router_agent)]
async fn the_cluster_router_follows_retired_and_older_mailpit_routes(app: Application) {
    use crate::api::routes::mailpit;

    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    let own = "mailpit.mmember.orbit";
    own_mailpit_route(own).await;
    activate(&s).await;
    assert!(proxies(&s, own) && answers(own).await);
    mailpit::retire_node_route(&s, "mmember", "retire")
        .await
        .unwrap();
    assert!(db::routes::by_domain(own).await.unwrap().is_none());
    assert!(!proxies(&s, own) && !answers(own).await);
    assert!(proxies(&s, "direct-shop.orbit"));

    super::mailpit::seed_fleet_route(&s, "mmember").await;
    let holder = db::get_node("mmember").await.unwrap().unwrap();
    let desired = || mailpit::Desired::new(&s, &holder).unwrap();
    assert!(desired().needs_converge(&s).await.unwrap());
    desired().publish(&s, "publish").await.unwrap();
    assert!(!desired().needs_converge(&s).await.unwrap());
    assert!(proxies(&s, INBOX));
}

/// Direct mode answers the inbox only once a mode change proved it: never the holder's address on the Route's word.
#[laravel::test(app = router_agent)]
async fn a_direct_cluster_answers_the_fleet_mailpit_only_once_proved(app: Application) {
    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    activate(&s).await;
    let set = async |body: Value| {
        let op = mode_set(&s, body).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    };
    set(json!({"mode": "direct"})).await;
    add_mail_dev(&s).await;
    let zone = zone_answer(&s).await;
    assert_eq!(zone["records"][INBOX], WITHHELD, "{zone}");
    assert_eq!(zone["records"]["direct-shop.orbit"], "10.44.0.11");

    set(json!({"mode": "router", "router": "mrouter"})).await;
    assert!(proxies(&s, INBOX));
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.10");

    set(json!({"mode": "direct"})).await;
    let direct = db::vpn::direct_answers().await.unwrap();
    let names: Vec<&str> = direct[0].names.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(names, ["direct-shop.orbit", INBOX]);
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.11");
}

/// The address of a name the zone keeps from resolving.
const WITHHELD: &str = "0.0.0.0";

/// The names `mmember` proved in direct mode go with their Mailpit Routes, and a returning holder needs a new proof.
#[laravel::test(app = router_agent)]
async fn a_direct_proof_goes_with_its_mailpit_route(app: Application) {
    use crate::api::routes::mailpit;

    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    activate(&s).await;
    add_mail_dev(&s).await;
    let own = "mailpit.mmember.orbit";
    own_mailpit_route(own).await;
    let op = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let proofs = async || -> Vec<String> {
        let direct = db::vpn::direct_answers().await.unwrap();
        direct[0].names.iter().map(|n| n.name.clone()).collect()
    };
    assert_eq!(proofs().await, ["direct-shop.orbit", own, INBOX]);

    mailpit::retire_node_route(&s, "mmember", "retire")
        .await
        .unwrap();
    assert_eq!(proofs().await, ["direct-shop.orbit", INBOX]);
    let policy = last_config(&s, "mmember")["direct_clients"].clone();
    assert_eq!(policy.as_array().unwrap().len(), 2, "{policy}");

    let op = router_operation(
        &s,
        Method::DELETE,
        "/api/v1/nodes/mmember/roles/mail-dev",
        Some(json!({"force": true})),
        "node.role_remove",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(proofs().await, ["direct-shop.orbit"]);
    // What the hub was sent last, and what a rebuild gives.
    let runs = s.bus.agent().unwrap().runs();
    let sent = runs
        .iter()
        .rfind(|run| run.kind == orbit_proto::action::VPN_CONVERGE)
        .unwrap();
    for records in [
        &sent.params["dns"]["records"],
        &zone_answer(&s).await["records"],
    ] {
        assert_eq!(records["direct-shop.orbit"], "10.44.0.11");
        assert!(
            records[INBOX].is_null() && records[own].is_null(),
            "{records}"
        );
    }

    add_mail_dev(&s).await;
    assert_eq!(proofs().await, ["direct-shop.orbit"]);
    assert_eq!(zone_answer(&s).await["records"][INBOX], WITHHELD);
}

/// A holder whose Mailpit was published before its Cluster routed it has no rule for the Router. A change of another
/// member's Route gives it one before the Router and DNS take the name, or leaves the name out.
#[laravel::test(app = router_agent)]
async fn another_members_change_routes_an_older_mailpit_only_with_its_holders_rule(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, Some(1)).await;
    activate(&s).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    let holder = db::get_node("mmail").await.unwrap().unwrap();
    let desired = || crate::api::routes::mailpit::Desired::new(&s, &holder).unwrap();

    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("mmail"));
    private_route(&s, "mmember", "one.orbit").await;
    assert!(proxies(&s, "one.orbit") && answers("one.orbit").await);
    assert!(!proxies(&s, INBOX) && !answers(INBOX).await);
    assert!(desired().needs_converge(&s).await.unwrap());

    refuses.set(None);
    let before = agent.runs().len();
    private_route(&s, "mmember", "two.orbit").await;
    let runs = agent.runs().split_off(before);
    let rule = configurations(&runs, "mmail").remove(0);
    assert_eq!(
        rule.1["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );
    let router = configurations(&runs, "mrouter").remove(0);
    assert!(router.1["proxies"].to_string().contains(INBOX));
    assert!(rule.0 < router.0 && router.0 < announced(&runs, "10.44.0.10"));
    assert!(!desired().needs_converge(&s).await.unwrap());

    // The Cluster answers for it now: the next change leaves the holder alone.
    let before = agent.runs().len();
    private_route(&s, "mmember", "three.orbit").await;
    assert!(configurations(&agent.runs().split_off(before), "mmail").is_empty());
}

/// Activating, deactivating, joining and leaving move the inbox's visitors between its holder and the Router. Both ways
/// work before DNS moves and until cached answers expired.
#[laravel::test(app = router_agent)]
async fn the_fleet_mailpit_answers_on_both_paths_while_dns_moves(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, Some(1)).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    let change = async |method: Method, path: &str, body: Option<Value>, kind: &str| {
        let before = agent.runs().len();
        let op = router_operation(&s, method, path, body, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        agent.runs().split_off(before)
    };
    let member = "/api/v1/clusters/1/nodes/mmail";
    let (activate, deactivate) = (
        "/api/v1/clusters/1/activate",
        "/api/v1/clusters/1/deactivate",
    );
    for (method, path, kind) in [
        (Method::POST, activate, "cluster.activate"),
        (Method::PUT, member, "cluster.node_add"),
    ] {
        let runs = change(method, path, None, kind).await;
        let configs = configurations(&runs, "mmail");
        let moved = announced(&runs, "10.44.0.10");
        assert_eq!(configs.len(), 2, "{kind}: {configs:?}");
        assert!(configs[0].0 < moved && moved < configs[1].0, "{kind}");
        assert_both_paths(&configs[0].1);
        // The holder's firewall lets the Router in over the LAN before its readiness probe, and until the end.
        let doors = lan_doors(&runs);
        let probed = runs
            .iter()
            .position(|run| run.kind == orbit_proto::action::CLUSTER_ROUTER_PROBE)
            .unwrap();
        assert!(doors[0].0 < probed && probed < moved, "{kind}");
        for (_, sources) in &doors {
            assert_eq!(sources, &["192.168.6.10"], "{kind}: {doors:?}");
        }
        assert_eq!(
            configs[1].1["member_sources"],
            json!(["10.44.0.10", "192.168.6.10"])
        );
        assert!(configs[1].1.get("direct_clients").is_none(), "{kind}");
        if kind == "cluster.activate" {
            // Its other members open as before.
            let other = configurations(&runs, "mmember").remove(0).1;
            assert_eq!(other["member_sources"], json!([]));
            assert!(other.get("direct_clients").is_none());
        }

        // And back.
        let (method, path, body, kind) = if kind == "cluster.activate" {
            let force = Some(json!({"force": true}));
            (Method::DELETE, member, force, "cluster.node_remove")
        } else {
            (Method::POST, deactivate, None, "cluster.deactivate")
        };
        let runs = change(method, path, body, kind).await;
        let configs = configurations(&runs, "mmail");
        let moved = announced(&runs, "10.44.0.12");
        assert_eq!(configs.len(), 2, "{kind}: {configs:?}");
        assert!(configs[0].0 < moved && moved < configs[1].0, "{kind}");
        assert_both_paths(&configs[0].1);
        assert!(configs[1].1.is_null(), "{kind}: {configs:?}");
        if kind == "cluster.node_remove" {
            let doors = lan_doors(&runs);
            // The Router's way in stays open through the grace, whoever sends the firewall meanwhile.
            for (at, sources) in &doors {
                let open: &[&str] = if *at < configs[1].0 {
                    &["192.168.6.10"]
                } else {
                    &[]
                };
                assert_eq!(sources, open, "{doors:?}");
            }
            assert!(doors.last().unwrap().0 > configs[1].0, "{doors:?}");
            assert!(clusters::departing_nodes().await.unwrap().is_empty());
        }
    }
}

/// The Cluster LAN firewall orders `mmail` got in `runs`: position, and the sources that reach its Caddy.
fn lan_doors(runs: &Runs) -> Vec<(usize, Vec<String>)> {
    runs.iter()
        .enumerate()
        .filter(|(_, run)| run.node == "mmail" && run.kind == orbit_proto::action::FIREWALL_APPLY)
        .map(|(at, run)| (at, https_sources(&run.params)))
        .collect()
}

/// `mmail` holds the fleet's Mailpit in an active Cluster behind `mrouter`.
async fn routed_mail_member(s: &TestState) {
    routed_cluster(s, "direct-shop.orbit").await;
    mail_member(s, Some(1)).await;
    super::mailpit::seed_fleet_route(s, "mmail").await;
    activate(s).await;
}

async fn detach_mail_member(s: &TestState) -> Value {
    router_operation(
        s,
        Method::DELETE,
        "/api/v1/clusters/1/nodes/mmail",
        Some(json!({"force": true})),
        "cluster.node_remove",
    )
    .await
}

/// The last Cluster configuration `mmail` took, and the position of its last site order.
fn mail_config(s: &TestState) -> (usize, Value, usize) {
    let runs = s.bus.agent().unwrap().runs();
    let (at, config) = configurations(&runs, "mmail").pop().unwrap();
    let sites = runs
        .iter()
        .rposition(|run| {
            run.node == "mmail" && run.kind == orbit_proto::action::ROUTE_CADDY_CONVERGE
        })
        .unwrap_or_default();
    (at, config, sites)
}

/// The Router refuses its configuration after a holder's detach grace: the node still lets go of the former Cluster, so a
/// new private Route on it answers directly.
#[laravel::test(app = router_agent)]
async fn a_detached_mailpit_holder_drops_the_cluster_whatever_the_router_answers(app: Application) {
    let s = state(&app).await;
    routed_mail_member(&s).await;
    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("mrouter"));
    let before = s.bus.agent().unwrap().runs().len();
    let op = detach_mail_member(&s).await;
    assert_eq!(op["status"], "failed", "{op}");
    let runs = s.bus.agent().unwrap().runs().split_off(before);
    let configs = configurations(&runs, "mmail");
    // Cached answers still reached it through the Router until DNS had moved.
    assert_both_paths(&configs[0].1);
    let moved = announced(&runs, "10.44.0.12");
    assert!(configs[0].0 < moved && moved < configs[1].0);
    assert!(configs[1].1.is_null());
    assert!(lan_doors(&runs).last().unwrap().1.is_empty());
    // The holder let go of it. The Router has yet to take what it refused, which opens nobody's firewall.
    let outdated = clusters::departing_nodes().await.unwrap();
    assert_eq!(outdated, [("mrouter".to_owned(), 1)]);
    assert!(clusters::departing_mail_holders().await.unwrap().is_empty());

    private_route(&s, "mmail", "fresh.orbit").await;
    let (_, config, _) = mail_config(&s);
    assert!(config.is_null(), "{config}");
    assert_eq!(
        zone_answer(&s).await["records"]["fresh.orbit"],
        "10.44.0.12"
    );
}

/// The detached node itself does not take the change: the departure stays recorded. No new Route is published over the
/// old rule, and the next Route change, or a Hub restart, finishes it without the node rejoining.
#[laravel::test(app = router_agent)]
async fn an_unfinished_departure_ends_before_the_next_route_or_after_a_restart(app: Application) {
    let s = state(&app).await;
    routed_mail_member(&s).await;
    let refuses = app.resolve::<Refuses>().await;
    let departing = async || clusters::departing_nodes().await.unwrap();
    refuses.set(Some("clear mmail"));
    let op = detach_mail_member(&s).await;
    assert_eq!(op["status"], "failed", "{op}");
    assert!(!proxies(&s, INBOX), "the Router let go of it all the same");
    assert_eq!(departing().await, [("mmail".to_owned(), 1)]);

    let (_, _, sites) = mail_config(&s);
    let create = async |domain: &str| {
        let body = Some(route_body("mmail", domain));
        router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await
    };
    let op = create("early.orbit").await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(
        mail_config(&s).2,
        sites,
        "no site was sent over the old rule"
    );

    refuses.set(None);
    let op = create("fresh.orbit").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let (cleared, config, sites) = mail_config(&s);
    assert!(config.is_null() && cleared < sites, "{config}");
    assert!(departing().await.is_empty());

    // A Hub that stopped before the node let go finishes at its start.
    clusters::record_departure(1, "mmail", Utc::now())
        .await
        .unwrap();
    crate::operations::clusters::resume_departures(crate::AppState::clone(&s)).await;
    assert!(mail_config(&s).0 > cleared);
    assert!(departing().await.is_empty());
}

/// The hub serves the new zone and the detach waits for cached answers to expire: converging the holder's sites, or a
/// peer policy push, leaves the Router's way in open. The detach closes it itself.
#[laravel::test(app = router_agent)]
async fn a_converge_during_a_detach_leaves_both_mailpit_paths_open(app: Application) {
    let s = state(&app).await;
    routed_mail_member(&s).await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let body = Some(json!({"force": true}));
    let path = "/api/v1/clusters/1/nodes/mmail";
    let (status, detach) = call(&s, Method::DELETE, path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{detach}");
    agent.wait_for_held_receipt().await;
    // The hub took the holder's own address, and the membership is gone.
    announced(&agent.runs().split_off(before), "10.44.0.12");
    assert!(clusters::for_member("mmail").await.unwrap().is_none());

    let converge = async || {
        let body = Some(json!({"node": "mmail"}));
        let path = "/api/v1/routes/converge";
        let op = router_operation(&s, Method::POST, path, body, "route.caddy_converge").await;
        assert_eq!(op["status"], "succeeded", "{op}");
    };
    converge().await;
    crate::vpn::sync_cluster_peers_now(&s).await;
    let runs = agent.runs().split_off(before);
    let configs = configurations(&runs, "mmail");
    assert_eq!(configs.len(), 1, "{configs:?}");
    assert_both_paths(&configs[0].1);
    let doors = lan_doors(&runs);
    assert!(!doors.is_empty(), "the policy push reached the holder");
    for (_, sources) in &doors {
        assert_eq!(sources, &["192.168.6.10"], "{doors:?}");
    }
    assert!(!clusters::departing_nodes().await.unwrap().is_empty());

    s.bus.release_held();
    let id = detach["data"]["id"].as_str().unwrap();
    let op = crate::api::tests::finished(&s, id).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    let configs = configurations(&runs, "mmail");
    assert_eq!(configs.len(), 2, "{configs:?}");
    assert!(configs[1].1.is_null());
    assert!(lan_doors(&runs).last().unwrap().1.is_empty());
    assert!(clusters::departing_nodes().await.unwrap().is_empty());

    // A departure a failed change left is a converge's to finish, with the firewall rule.
    clusters::record_departure(1, "mmail", Utc::now())
        .await
        .unwrap();
    let before = agent.runs().len();
    converge().await;
    let runs = agent.runs().split_off(before);
    assert!(configurations(&runs, "mmail")[0].1.is_null());
    assert!(lan_doors(&runs).last().unwrap().1.is_empty());
    assert!(clusters::departing_nodes().await.unwrap().is_empty());
}

/// Direct mode closes the holder's LAN door with the Router, and leaving direct mode opens it before the Router's probe.
#[laravel::test(app = router_agent)]
async fn a_mode_change_opens_the_mailpit_holder_to_its_router_and_closes_it(app: Application) {
    let s = state(&app).await;
    routed_mail_member(&s).await;
    let agent = s.bus.agent().unwrap();
    let set = async |body: Value| {
        let before = agent.runs().len();
        let op = mode_set(&s, body).await;
        assert_eq!(op["status"], "succeeded", "{op}");
        agent.runs().split_off(before)
    };
    let runs = set(json!({"mode": "direct"})).await;
    assert!(lan_doors(&runs).last().unwrap().1.is_empty());
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.12");

    let runs = set(json!({"mode": "router", "router": "mrouter"})).await;
    let doors = lan_doors(&runs);
    let probed = runs
        .iter()
        .position(|run| run.kind == orbit_proto::action::CLUSTER_ROUTER_PROBE)
        .unwrap();
    assert!(doors[0].0 < probed && probed < announced(&runs, "10.44.0.10"));
    assert_eq!(doors.last().unwrap().1, ["192.168.6.10"]);
}

/// A holder whose firewall stays closed to the Router never joins: the Router's probe would fail, and DNS never moves.
#[laravel::test(app = router_agent)]
async fn a_mailpit_holder_closed_to_the_router_does_not_join(app: Application) {
    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, None).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    activate(&s).await;
    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("lan mmail"));
    let path = "/api/v1/clusters/1/nodes/mmail";
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["status"], "failed", "{op}");
    assert!(!proxies(&s, INBOX) && !answers(INBOX).await);
    assert!(mail_config(&s).1.is_null());
    assert!(clusters::departing_nodes().await.unwrap().is_empty());
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.12");

    refuses.set(None);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(zone_answer(&s).await["records"][INBOX], "10.44.0.10");
}

/// Replacing a Router that holds the inbox itself: until cached answers expired, the old and the new Router may each
/// bring the other's visitors, and afterwards only the serving one is trusted.
#[laravel::test(app = router_agent)]
async fn a_router_that_holds_the_fleet_mailpit_trusts_the_other_one_through_a_cutover(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, Some(1)).await;
    activate(&s).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    let network = crate::access::WireGuardNetwork::configured().cidr();
    let inbox = json!([{"domain": INBOX, "clients": [network]}]);
    let (first, mail) = (
        json!(["10.44.0.10", "192.168.6.10"]),
        json!(["10.44.0.12", "192.168.6.12"]),
    );
    for (router, address, trusted_after) in [
        ("mmail", "10.44.0.12", json!([])),
        ("mrouter", "10.44.0.10", first.clone()),
    ] {
        let before = agent.runs().len();
        let path = format!("/api/v1/clusters/1/router/{router}");
        let op = router_operation(&s, Method::PUT, &path, None, "cluster.router_set").await;
        assert_eq!(op["status"], "succeeded", "{op}");
        let runs = agent.runs().split_off(before);
        let configs = configurations(&runs, "mmail");
        let moved = announced(&runs, address);
        let staged = &configs.iter().rfind(|(at, _)| *at < moved).unwrap().1;
        // The other Router is `mrouter` both times: first the retiring one, then the candidate.
        assert_eq!(staged["member_sources"], first, "{router}: {staged}");
        assert_eq!(staged["direct_clients"], inbox, "{router}: {staged}");
        assert_eq!(staged["router_sources"], json!([network]));
        assert!(staged["proxies"].to_string().contains("direct-shop.orbit"));
        let last = &configs.last().unwrap();
        assert!(moved < last.0);
        assert_eq!(last.1["member_sources"], trusted_after, "{router}");
        assert!(last.1.get("direct_clients").is_none(), "{router}");
        let member = last_config(&s, "mmember");
        let serving = if router == "mmail" { &mail } else { &first };
        assert_eq!(&member["member_sources"], serving);
    }
}

/// A forced recovery ends without a Router: the hub is sent the holder's own address once the Cluster is inactive.
#[laravel::test(app = router_agent)]
async fn a_forced_recovery_answers_the_fleet_mailpit_at_its_holder(app: Application) {
    let s = state(&app).await;
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, Some(1)).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    activate(&s).await;
    let router = Some("mrouter");
    clusters::set_router(
        1,
        router,
        Some("activating"),
        None,
        clusters::State::Active,
        Utc::now(),
    )
    .await
    .unwrap();
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let op = router_operation(
        &s,
        Method::DELETE,
        "/api/v1/clusters/1/router",
        Some(json!({"force": true})),
        "cluster.router_unset",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    let configs = configurations(&runs, "mmail");
    assert_both_paths(&configs[0].1);
    assert!(configs.last().unwrap().1.is_null());
    announced(&runs, "10.44.0.12");
}

/// The hub refuses the zone after the Router took the inbox: ordinary converges of the unchanged holder publish it
/// until the hub has it, and only then succeed.
#[laravel::test(app = router_agent)]
async fn a_holder_converge_retries_private_dns_the_hub_refused(app: Application) {
    use orbit_proto::{action, state as report};

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    mail_member(&s, Some(1)).await;
    activate(&s).await;
    super::mailpit::seed_fleet_route(&s, "mmail").await;
    let known = report::KnownRoles {
        known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
        capabilities: vec![orbit_proto::DNS_CONVERGE_CAPABILITY.into()],
        ..Default::default()
    };
    s.node_states.record_known_roles("vpn", known);
    crate::vpn::converge_node(&s, "mmail", crate::vpn::PeerConverge::Full)
        .await
        .unwrap();
    let peer = agent
        .runs()
        .into_iter()
        .rfind(|run| run.node == "mmail" && run.kind == action::NODE_WIREGUARD_CONVERGE)
        .unwrap();
    let mut state: report::NodeState = serde_json::from_value(json!({
        "node": "mmail",
        "observed_at": Utc::now(),
        "roles": {"mail-dev": {"planned": "p", "applied": "p", "drift": []}},
        "tools": {},
        "settings": "",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "firewall": {"mode": "enforce", "detected_mode": "enforce", "in_sync": true,
            "transport_ports": s.firewall_ports.transport()},
    }))
    .unwrap();
    state.pki = crate::pki::reported("mmail").await;
    // It holds the firewall snapshot the Hub wants.
    let held = db::get_node("mmail").await.unwrap().unwrap().firewall;
    state.firewall.as_mut().unwrap().applied = held.wanted;
    state.wireguard_peer = Some(report::WireGuardPeerState {
        input_digest: report::wireguard_peer_input_digest(&peer.params).unwrap(),
        public_key: MAIL_KEY.into(),
    });
    s.node_states.record(state, Utc::now());

    let converge = async || {
        let before = agent.runs().len();
        let path = "/api/v1/nodes/mmail/converge";
        let op = router_operation(&s, Method::POST, path, None, "node.converge").await;
        let runs = agent.runs().split_off(before);
        let sent: Vec<_> = runs
            .into_iter()
            .filter(|run| run.kind != action::FIREWALL_APPLY)
            .collect();
        (op, sent)
    };
    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("vpn"));
    for attempt in 1..=2 {
        let (op, runs) = converge().await;
        assert_eq!(op["status"], "failed", "{attempt}: {op}");
        assert!(runs.iter().any(|run| run.kind == action::DNS_CONVERGE));
        assert!(proxies(&s, INBOX) && answers(INBOX).await);
    }
    refuses.set(None);
    let (op, runs) = converge().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let zone = runs
        .iter()
        .rfind(|run| run.kind == action::DNS_CONVERGE)
        .unwrap();
    assert_eq!(zone.params["zone"]["records"][INBOX], "10.44.0.10");
    // The role and the peer were in sync throughout: only the outstanding publication asked for work.
    assert!(runs.iter().all(
        |run| run.kind != action::NODE_CONVERGE && run.kind != action::NODE_WIREGUARD_CONVERGE
    ));
    let (op, runs) = converge().await;
    assert_eq!(
        op["result"]["nodes"]["mmail"]["status"], "unchanged",
        "{op}"
    );
    assert!(runs.is_empty(), "{runs:?}");
}

#[laravel::test(app = router_agent)]
async fn cluster_mode_round_trips_router_direct_router_with_proved_dns(app: Application) {
    use orbit_proto::action;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "direct-shop.orbit").await;
    // Inactive: there is nothing to route yet.
    refuse(
        &s,
        Method::PUT,
        MODE,
        Some(json!({"mode": "direct"})),
        StatusCode::CONFLICT,
        "cluster.inactive",
    )
    .await;
    activate(&s).await;
    assert_router_mode(&s, "direct-shop.orbit").await;

    // router -> direct: capability, deny then allow probes, then the proved owner answers.
    let before = agent.runs().len();
    let op = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["mode"], "direct");
    let runs = &agent.runs()[before..];
    let probes: Vec<_> = runs
        .iter()
        .filter(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        .collect();
    // Every member answers the capability probe before anything changes.
    assert!(
        probes[..2]
            .iter()
            .all(|run| run.params["probes"] == json!([]))
    );
    let first_config = runs
        .iter()
        .position(|run| run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .unwrap();
    let first_probe = runs
        .iter()
        .position(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        .unwrap();
    assert!(first_probe < first_config);
    let access: Vec<_> = probes[2..]
        .iter()
        .flat_map(|run| run.params["probes"].as_array().unwrap().clone())
        .map(|probe| {
            (
                probe["address"].as_str().unwrap().to_owned(),
                probe["access"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        access,
        [
            ("10.44.0.11:443".to_owned(), "denied".to_owned()),
            ("10.44.0.11:443".to_owned(), "allowed".to_owned()),
        ]
    );
    // DNS moves only after every probe passed.
    let dns = runs
        .iter()
        .position(|run| run.kind == action::VPN_CONVERGE)
        .unwrap();
    assert!(
        runs[..dns]
            .iter()
            .rposition(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
            .is_some_and(|probe| probe < dns)
    );
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Direct);
    assert_eq!(cluster.router, None);
    assert_eq!(cluster.router_status, None);
    assert_eq!(cluster.retiring_router, None);
    assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    let direct = db::vpn::direct_answers().await.unwrap();
    assert_eq!(direct[0].names[0].name, "direct-shop.orbit");
    let zone = zone_answer(&s).await;
    assert_eq!(zone["records"]["direct-shop.orbit"], "10.44.0.11");
    assert_eq!(zone["overrides"], json!({}));
    let member = last_config(&s, "mmember");
    assert_eq!(member["member_sources"], json!([]));
    assert_eq!(member["direct_clients"][0]["domain"], "direct-shop.orbit");
    assert_eq!(
        member["direct_clients"][0]["clients"],
        json!(["10.44.0.0/24"])
    );
    // The former Router withdrew its proxies; public ingress is not part of any Cluster configuration.
    assert!(last_config(&s, "mrouter").is_null());
    let (status, skipped) = call(&s, Method::PUT, MODE, Some(json!({"mode": "direct"}))).await;
    assert_eq!(status, StatusCode::OK, "{skipped}");
    assert_eq!(skipped["meta"]["skipped"], "cluster.mode_unchanged");

    // direct -> router needs an explicit Router.
    refuse(
        &s,
        Method::PUT,
        MODE,
        Some(json!({"mode": "router"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    let before = agent.runs().len();
    let op = mode_set(&s, json!({"mode": "router", "router": "mrouter"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(op["result"]["router"], "mrouter");
    let runs = &agent.runs()[before..];
    let probe = runs
        .iter()
        .position(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        .unwrap();
    // Members keep direct access while the Router stages.
    let staged = runs[..probe]
        .iter()
        .find(|run| run.node == "mmember" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .unwrap();
    assert_eq!(
        staged.params["config"]["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );
    assert_eq!(
        staged.params["config"]["direct_clients"][0]["domain"],
        "direct-shop.orbit"
    );
    assert_router_mode(&s, "direct-shop.orbit").await;
}

#[laravel::test(app = router_agent)]
async fn cluster_mode_refuses_legacy_agents_and_rolls_back_refused_dns(app: Application) {
    use orbit_proto::action;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "refused-shop.orbit").await;
    // A member only this test names, so its legacy Orbit Agent never meets another test's probes.
    node("legacy", None).await;
    db::vpn::set_wireguard_ip("legacy", Some("10.44.0.12".parse().unwrap()))
        .await
        .unwrap();
    db::record_seal_key("legacy", &agent.seal_key("legacy"))
        .await
        .unwrap();
    crate::presence::test_seen("legacy", "0.1.0", Utc::now())
        .await
        .unwrap();
    let (status, added) = call(&s, Method::PUT, "/api/v1/clusters/1/nodes/legacy", None).await;
    assert_eq!(status, StatusCode::OK, "{added}");
    activate(&s).await;
    refuse(
        &s,
        Method::PUT,
        MODE,
        Some(json!({"mode": "direct", "router": "mrouter"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    refuse(
        &s,
        Method::PUT,
        MODE,
        Some(json!({"mode": "sideways"})),
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
    )
    .await;
    let (status, same) = call(
        &s,
        Method::PUT,
        MODE,
        Some(json!({"mode": "router", "router": "mrouter"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{same}");
    assert_eq!(same["meta"]["skipped"], "cluster.mode_unchanged");

    // An Orbit Agent without the capability flag is refused before any member changes.
    LEGACY_AGENTS.lock().unwrap().push("legacy");
    let before = agent.runs().len();
    let refused = mode_set(&s, json!({"mode": "direct"})).await;
    LEGACY_AGENTS.lock().unwrap().retain(|n| *n != "legacy");
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error_code"], "cluster.direct_capability_missing");
    assert!(
        agent.runs()[before..]
            .iter()
            .all(|run| run.kind != action::CLUSTER_CADDY_CONFIGURE
                && run.kind != action::VPN_CONVERGE)
    );
    assert_router_mode(&s, "refused-shop.orbit").await;

    // The hub refuses the direct answers: prior DNS, policy and Router selection come back.
    REFUSE_DIRECT_DNS.lock().unwrap().push("refused-shop.orbit");
    let refused = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error_code"], "vpn.apply_failed");
    assert_router_mode(&s, "refused-shop.orbit").await;
    assert!(
        !last_config(&s, "mrouter")["proxies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[laravel::test(app = router_agent)]
async fn cluster_mode_never_follows_router_loss(app: Application) {
    let s = state(&app).await;
    routed_cluster(&s, "lost-shop.orbit").await;
    activate(&s).await;
    let op = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");

    // Direct mode freezes everything that would change its proved names.
    for (method, path, body) in [
        (Method::PUT, "/api/v1/clusters/1/router/mrouter", None),
        (Method::POST, "/api/v1/clusters/1/deactivate", None),
        (
            Method::DELETE,
            "/api/v1/clusters/1/nodes/mmember",
            Some(json!({"force": true})),
        ),
    ] {
        refuse(
            &s,
            method,
            path,
            body,
            StatusCode::CONFLICT,
            "cluster.direct_mode_active",
        )
        .await;
    }
    refuse(
        &s,
        Method::POST,
        "/api/v1/routes",
        Some(route_body("mmember", "another.orbit")),
        StatusCode::CONFLICT,
        "cluster.direct_mode_active",
    )
    .await;
    let (status, unset) = call(
        &s,
        Method::DELETE,
        "/api/v1/clusters/1/router",
        Some(json!({"force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{unset}");
    assert_eq!(unset["meta"]["skipped"], "cluster.router_unchanged");
    assert_eq!(
        clusters::get(1).await.unwrap().unwrap().mode,
        clusters::Mode::Direct
    );

    // Back in Router mode, a Router stuck in `activating` recovers through a forced unset: never into direct mode.
    let op = mode_set(&s, json!({"mode": "router", "router": "mrouter"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    clusters::set_router(
        1,
        Some("mrouter"),
        Some("activating"),
        None,
        clusters::State::Active,
        Utc::now(),
    )
    .await
    .unwrap();
    let op = router_operation(
        &s,
        Method::DELETE,
        "/api/v1/clusters/1/router",
        Some(json!({"force": true})),
        "cluster.router_unset",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Router);
    assert_eq!(cluster.router, None);
    assert_eq!(cluster.state, clusters::State::Inactive);
    assert!(db::vpn::direct_answers().await.unwrap().is_empty());
    // A Cluster that lost its Router serves its member's name directly only as a detached, inactive Cluster.
    assert_eq!(
        zone_answer(&s).await["records"]["lost-shop.orbit"],
        "10.44.0.11"
    );
}

#[laravel::test(app = router_agent)]
async fn cluster_mode_retry_proves_and_republishes_before_withdrawing_the_router(app: Application) {
    use orbit_proto::action;

    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    routed_cluster(&s, "retry-shop.orbit").await;
    activate(&s).await;
    // A cutover recorded `direct` but stopped before publication, or whose rollback failed: the hub still holds
    // only the Router's answer and members admit only the Router.
    clusters::set_routing(
        1,
        clusters::Mode::Direct,
        None,
        Some("withdrawing"),
        Some("mrouter"),
        Utc::now(),
    )
    .await
    .unwrap();
    assert!(db::vpn::direct_answers().await.unwrap().is_empty());
    assert_eq!(
        zone_answer(&s).await["records"]["retry-shop.orbit"],
        "10.44.0.10"
    );

    // A retry whose publication fails keeps the Router serving and members admitting it.
    REFUSE_DIRECT_DNS.lock().unwrap().push("retry-shop.orbit");
    let refused = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert_eq!(refused["error_code"], "vpn.apply_failed");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.router_status.as_deref(), Some("withdrawing"));
    assert_eq!(cluster.retiring_router.as_deref(), Some("mrouter"));
    assert!(
        !last_config(&s, "mrouter")["proxies"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let member = last_config(&s, "mmember");
    assert_eq!(
        member["member_sources"],
        json!(["10.44.0.10", "192.168.6.10"])
    );
    assert_eq!(member["direct_clients"][0]["domain"], "retry-shop.orbit");
    // The stored answers stay what the hub serves: the Router's.
    assert!(db::vpn::direct_answers().await.unwrap().is_empty());
    assert_eq!(
        zone_answer(&s).await["records"]["retry-shop.orbit"],
        "10.44.0.10"
    );

    // The retry proves every name again, publishes the direct answers, then withdraws the Router.
    let before = agent.runs().len();
    let op = mode_set(&s, json!({"mode": "direct"})).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = &agent.runs()[before..];
    let accesses: Vec<_> = runs
        .iter()
        .filter(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        .flat_map(|run| run.params["probes"].as_array().unwrap().clone())
        .map(|probe| probe["access"].as_str().unwrap().to_owned())
        .collect();
    assert!(accesses.contains(&"denied".to_owned()), "{accesses:?}");
    assert!(accesses.contains(&"allowed".to_owned()), "{accesses:?}");
    let published = runs
        .iter()
        .position(|run| {
            run.kind == action::VPN_CONVERGE
                && run.params["dns"]["records"]["retry-shop.orbit"] == "10.44.0.11"
        })
        .unwrap();
    let withdrawn = runs
        .iter()
        .position(|run| {
            run.node == "mrouter"
                && run.kind == action::CLUSTER_CADDY_CONFIGURE
                && run.params["config"].is_null()
        })
        .unwrap();
    assert!(published < withdrawn);
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Direct);
    assert_eq!(cluster.router_status, None);
    assert_eq!(cluster.retiring_router, None);
    assert!(db::vpn::cluster_answers().await.unwrap().is_empty());
    assert_eq!(
        zone_answer(&s).await["records"]["retry-shop.orbit"],
        "10.44.0.11"
    );
    assert_eq!(last_config(&s, "mmember")["member_sources"], json!([]));
}

/// `live_cluster` with a second Route owner: `joining` serves `joining.prod` through the Router.
async fn two_owner_cluster(s: &TestState) {
    live_cluster(s).await;
    let op = router_operation(s, Method::PUT, JOINING_MEMBER, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    private_route(s, "joining", "joining.prod").await;
}

async fn patch_node(s: &TestState, node: &str, body: Value) -> (StatusCode, Value) {
    call(
        s,
        Method::PATCH,
        &format!("/api/v1/nodes/{node}"),
        Some(body),
    )
    .await
}

/// The Router's proxy upstream for `domain` in a Cluster configuration.
fn upstream(config: &Value, domain: &str) -> Value {
    config["proxies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|proxy| proxy["domain"] == domain)
        .map(|proxy| proxy["upstream"].clone())
        .unwrap_or(Value::Null)
}

fn sources(config: &Value) -> Vec<&str> {
    config["router_sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ip| ip.as_str().unwrap())
        .collect()
}

#[laravel::test(app = router_agent)]
async fn a_member_changes_its_lan_address_while_the_router_cluster_stays_active(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let initial = last_config(&s, "router");
    assert_eq!(upstream(&initial, "existing.prod"), "192.168.6.11:443");
    assert_eq!(upstream(&initial, "joining.prod"), "192.168.6.12:443");

    // Replace the upstream, retaining the obsolete source through staging.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": "192.168.6.21"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["lan_ip"], "192.168.6.21");
    assert_eq!(reply["meta"]["cluster_refresh"]["router"], "router");
    assert_eq!(reply["meta"]["cluster_refresh"]["probed"], 1);
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!(["192.168.6.11"])
    );
    let steps = membership_steps(&s, before);
    let kinds: Vec<_> = steps
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    assert_eq!(
        probe_targets(&steps[0]),
        [("existing.prod", "192.168.6.21:443")]
    );
    let staged = &steps[1].params["config"];
    assert_eq!(upstream(staged, "existing.prod"), "192.168.6.21:443");
    assert_eq!(upstream(staged, "joining.prod"), "192.168.6.12:443");
    assert!(sources(staged).contains(&"192.168.6.11"), "{staged}");
    assert_eq!(sources(staged), ["10.44.0.0/24", "192.168.6.11"]);
    let converged = &steps[2].params["config"];
    assert_eq!(converged["proxies"], staged["proxies"]);
    assert!(!sources(converged).contains(&"192.168.6.11"), "{converged}");
    assert_eq!(sources(converged), ["10.44.0.0/24"]);
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));

    // Clear the LAN address to use the WireGuard upstream.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply["data"]["lan_ip"].is_null());
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!(["192.168.6.21"])
    );
    let steps = membership_steps(&s, before);
    let kinds: Vec<_> = steps
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    assert_eq!(
        probe_targets(&steps[0]),
        [("existing.prod", "10.44.0.11:443")]
    );
    assert_eq!(
        upstream(&steps[1].params["config"], "existing.prod"),
        "10.44.0.11:443"
    );
    assert_eq!(
        upstream(&steps[1].params["config"], "joining.prod"),
        "192.168.6.12:443"
    );
    assert_eq!(reply["meta"]["cluster_refresh"]["dns"], Value::Null);
    let converged = &steps[2].params["config"];
    assert!(!sources(converged).contains(&"192.168.6.21"), "{converged}");
    assert_eq!(zone_answer(&s).await["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(zone_answer(&s).await["overrides"], json!({}));

    // Restore the LAN upstream.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": "192.168.6.31"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!([])
    );
    let steps = membership_steps(&s, before);
    let kinds: Vec<_> = steps
        .iter()
        .map(|r| (r.node.as_str(), r.kind.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.31:443");
    assert_eq!(upstream(&config, "joining.prod"), "192.168.6.12:443");
    assert_eq!(sources(&config), ["10.44.0.0/24"]);
    assert_eq!(reply["meta"]["cluster_refresh"]["dns"], Value::Null);
    assert_eq!(zone_answer(&s).await["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(zone_answer(&s).await["overrides"], json!({}));
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert_eq!(cluster.state, clusters::State::Active);
}

#[laravel::test(app = router_agent)]
async fn live_lan_changes_leave_other_members_untouched(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    for body in [
        json!({"lan_ip": "192.168.6.21"}),
        json!({"lan_ip": null}),
        json!({"lan_ip": "192.168.6.31"}),
    ] {
        let (status, reply) = patch_node(&s, "existing", body).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        // The other owner's site keeps its upstream in every Router configuration.
        assert_eq!(
            upstream(&last_config(&s, "router"), "joining.prod"),
            "192.168.6.12:443"
        );
    }
    // No member's Caddy was reconfigured: only the Router's sites and source list changed.
    let steps = membership_steps(&s, before);
    assert!(
        steps
            .iter()
            .filter(|run| run.kind != action::VPN_CONVERGE)
            .all(|run| run.node == "router"),
        "{steps:?}"
    );
    let runs = agent.runs();
    assert!(
        runs[before..]
            .iter()
            .filter(|run| run.kind == action::CLUSTER_CADDY_CONFIGURE)
            .all(|run| upstream(&run.params["config"], "joining.prod") == "192.168.6.12:443")
    );
}

#[laravel::test(app = router_agent)]
async fn live_lan_changes_refuse_what_needs_a_router_change(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let lan = |node: &'static str| async move { db::get_node(node).await.unwrap().unwrap().lan_ip };
    let refused = async |node: &str, body: Value, code: &str| {
        let (status, reply) = patch_node(&s, node, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], code, "{reply}");
    };

    // A Caddy port change, alone or with a LAN change.
    refused(
        "existing",
        json!({"settings": {"caddy_https_port": 8443}}),
        "cluster.router_change_required",
    )
    .await;
    refused(
        "existing",
        json!({"lan_ip": "192.168.6.50", "settings": {"caddy_https_port": 8443}}),
        "cluster.router_change_required",
    )
    .await;
    assert_eq!(lan("existing").await.as_deref(), Some("192.168.6.11"));
    // A duplicate LAN address within the Cluster.
    refused(
        "existing",
        json!({"lan_ip": "192.168.6.12"}),
        "cluster.lan_ip_conflict",
    )
    .await;
    // A Route owner without a WireGuard address keeps its LAN address.
    db::vpn::set_wireguard_ip("existing", None).await.unwrap();
    refused(
        "existing",
        json!({"lan_ip": null}),
        "cluster.lan_ip_required",
    )
    .await;
    db::vpn::set_wireguard_ip("existing", Some("10.44.0.11".parse().unwrap()))
        .await
        .unwrap();
    assert_eq!(lan("existing").await.as_deref(), Some("192.168.6.11"));

    // An unfinished Router change.
    let now = Utc::now();
    clusters::set_router(
        1,
        Some("router"),
        Some("staging"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    refused(
        "existing",
        json!({"lan_ip": "192.168.6.50"}),
        "cluster.router_change_required",
    )
    .await;
    clusters::set_router(
        1,
        Some("router"),
        Some("active"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    // Direct mode.
    clusters::set_routing(1, clusters::Mode::Direct, None, None, None, now)
        .await
        .unwrap();
    refused(
        "existing",
        json!({"lan_ip": "192.168.6.50"}),
        "cluster.router_change_required",
    )
    .await;
    assert_eq!(lan("existing").await.as_deref(), Some("192.168.6.11"));
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = router_agent)]
async fn a_failed_live_lan_refresh_is_reported_and_the_same_request_retries_it(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();

    // The new upstream fails its pre-commit probe: refused with route.probe_failed, old lan_ip kept,
    // Router Caddy untouched, and no pending refresh recorded.
    let before = agent.runs().len();
    *REFUSE_UPSTREAM.lock().unwrap() = Some("192.168.6.41:443");
    let body = json!({"lan_ip": "192.168.6.41"});
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(reply["error"]["code"], "route.probe_failed", "{reply}");
    assert!(reply.get("meta").is_none(), "{reply}");
    let node = db::get_node("existing").await.unwrap().unwrap();
    assert_eq!(
        node.lan_ip.as_deref(),
        Some("192.168.6.11"),
        "failed probe must keep the old lan_ip"
    );
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none(),
        "failed probe must record no pending refresh"
    );
    let steps = membership_steps(&s, before);
    assert_eq!(steps.len(), 1, "only the pre-commit probe ran: {steps:?}");
    assert_eq!(steps[0].kind, action::CLUSTER_ROUTER_PROBE);
    assert_eq!(
        upstream(&last_config(&s, "router"), "existing.prod"),
        "192.168.6.11:443"
    );

    // Once reachable, the same request passes its pre-commit probe, commits, and converges.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!(["192.168.6.11"])
    );
    let steps = membership_steps(&s, before);
    assert_eq!(
        probe_targets(&steps[0]),
        [("existing.prod", "192.168.6.41:443")]
    );
    let converged = last_config(&s, "router");
    assert!(
        !sources(&converged).contains(&"192.168.6.11"),
        "{converged}"
    );
    assert_eq!(upstream(&converged, "existing.prod"), "192.168.6.41:443");
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );

    // The Router refuses the staged Caddy configure of a clear: reported, then completed by the retry.
    *REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap() = Some("10.44.0.11:443");
    let body = json!({"lan_ip": null});
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    let pending = db::clusters::lan_refresh("existing")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pending.obsolete, ["192.168.6.41"]);
    assert!(sources(&last_config(&s, "router")).contains(&"192.168.6.41"));

    let (status, reply) = patch_node(&s, "existing", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(!sources(&last_config(&s, "router")).contains(&"192.168.6.41"));
    assert_eq!(
        upstream(&last_config(&s, "router"), "existing.prod"),
        "10.44.0.11:443"
    );
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );

    // Without a pending refresh, the same request is a plain no-op.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"], json!({"skipped": "node.unchanged"}));
    assert!(membership_steps(&s, before).is_empty());
}

#[laravel::test(app = router_agent)]
async fn a_full_router_apply_ends_an_unfinished_lan_refresh(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let cycle = async || {
        for (path, kind) in [
            ("/api/v1/clusters/1/deactivate", "cluster.deactivate"),
            ("/api/v1/clusters/1/activate", "cluster.activate"),
        ] {
            let op = router_operation(&s, Method::POST, path, None, kind).await;
            assert_eq!(op["status"], "succeeded", "{op}");
        }
    };

    // A failed post-commit refresh (Router Caddy configure refuses after probe passed), then the old procedure:
    // deactivate and activate. The reactivated Router converges on the new address and no longer admits the old one.
    *REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap() = Some("10.44.0.11:443");
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert!(sources(&last_config(&s, "router")).contains(&"192.168.6.11"));
    cycle().await;
    let config = last_config(&s, "router");
    assert!(!sources(&config).contains(&"192.168.6.11"), "{config}");
    assert_eq!(upstream(&config, "existing.prod"), "10.44.0.11:443");
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );

    // Restore LAN address, then fail a second post-commit refresh so a live Route publication keeps the old address.
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": "192.168.6.41"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    *REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap() = Some("10.44.0.11:443");
    let body = json!({"lan_ip": null});
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    private_route(&s, "joining", "second.prod").await;
    assert!(sources(&last_config(&s, "router")).contains(&"192.168.6.41"));

    // The same request on the deactivated Cluster ends the refresh, and activation admits only current addresses.
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        None,
        "cluster.deactivate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let (status, reply) = patch_node(&s, "existing", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply["meta"].get("cluster_refresh").is_none(), "{reply}");
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );
    activate(&s).await;
    let config = last_config(&s, "router");
    assert!(!sources(&config).contains(&"192.168.6.41"), "{config}");
    assert_eq!(upstream(&config, "existing.prod"), "10.44.0.11:443");
    assert_eq!(upstream(&config, "second.prod"), "192.168.6.12:443");
}

/// Makes `node` an operator-managed macOS peer with a WireGuard key, whose WireGuard address an operator sets.
async fn macos(node: &str, key: u8) {
    use base64::Engine as _;
    db::sql("UPDATE nodes SET platform = 'macos', wireguard_public_key = ?2 WHERE name = ?1")
        .unwrap()
        .bind(node)
        .bind(base64::engine::general_purpose::STANDARD.encode([key; 32]))
        .statement()
        .await
        .unwrap();
}

/// Waits until no queued VPN converge is left.
async fn vpn_settled() {
    for _ in 0..200 {
        let busy = db::sql(
            "SELECT 1 FROM operations WHERE kind = 'vpn.converge' AND status IN ('queued', 'running') LIMIT 1",
        )
        .unwrap()
        .scalar::<i64>()
        .await
        .unwrap();
        if busy.is_none() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("the VPN converge did not settle");
}

/// The last zone the hub accepted.
fn hub_zone(s: &TestState) -> Value {
    s.bus
        .agent()
        .unwrap()
        .runs()
        .into_iter()
        .rfind(|run| run.kind == orbit_proto::action::VPN_CONVERGE)
        .map(|run| run.params["dns"].clone())
        .unwrap()
}

fn wireguard_ip(node: &Value) -> &str {
    node["wireguard_ip"].as_str().unwrap_or_default()
}

/// `two_owner_cluster` where `joining` is a macOS Route owner without a LAN address: the Router reaches
/// `joining.prod` at its WireGuard address.
async fn wireguard_owner_cluster(s: &TestState) {
    live_cluster(s).await;
    db::sql("UPDATE nodes SET lan_ip = NULL WHERE name = 'joining'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    macos("joining", 3).await;
    let op = router_operation(s, Method::PUT, JOINING_MEMBER, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    private_route(s, "joining", "joining.prod").await;
    assert_eq!(
        upstream(&last_config(s, "router"), "joining.prod"),
        "10.44.0.12:443"
    );
}

#[laravel::test(app = router_agent)]
async fn a_member_without_routes_changes_its_wireguard_address_without_a_router_refresh(
    app: Application,
) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    // `mac` is a macOS member on the LAN without private Routes.
    let now = Utc::now();
    node("mac", Some("192.168.6.20")).await;
    db::vpn::set_wireguard_ip("mac", Some("10.44.0.20".parse().unwrap()))
        .await
        .unwrap();
    macos("mac", 4).await;
    crate::presence::test_seen("mac", "0.1.0", now)
        .await
        .unwrap();
    let op = router_operation(
        &s,
        Method::PUT,
        "/api/v1/clusters/1/nodes/mac",
        None,
        "cluster.node_add",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    vpn_settled().await;
    assert_eq!(hub_zone(&s)["requesters"]["10.44.0.20"], "mac");
    assert_eq!(hub_zone(&s)["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(hub_zone(&s)["overrides"], json!({}));
    let router = last_config(&s, "router");

    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "mac", json!({"wireguard_ip": "10.44.0.21"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(wireguard_ip(&reply["data"]), "10.44.0.21");
    assert!(reply.get("meta").is_none(), "{reply}");
    vpn_settled().await;
    // No Router or member Caddy changed, and no refresh is pending.
    assert!(
        membership_steps(&s, before)
            .iter()
            .all(|run| run.kind == action::VPN_CONVERGE),
        "{:?}",
        membership_steps(&s, before)
    );
    assert_eq!(last_config(&s, "router"), router);
    assert!(db::clusters::lan_refresh("mac").await.unwrap().is_none());
    // DNS identifies the member at its new address only, and members still resolve Cluster names to the Router WG IP.
    let zone = hub_zone(&s);
    assert_eq!(zone["requesters"]["10.44.0.21"], "mac", "{zone}");
    assert!(zone["requesters"].get("10.44.0.20").is_none(), "{zone}");
    assert_eq!(zone["suffixes"]["prod"], "10.44.0.10", "{zone}");
    assert_eq!(zone["overrides"], json!({}), "{zone}");
    assert_eq!(zone["suffixes"]["mac.orbit"], "10.44.0.21", "{zone}");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.state, clusters::State::Active);
    assert_eq!(cluster.active_router(), Some("router"));
}

#[laravel::test(app = router_agent)]
async fn the_router_follows_a_route_owners_new_wireguard_address_after_the_hub_accepts_it(
    app: Application,
) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    wireguard_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let initial = last_config(&s, "router");

    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "joining", json!({"wireguard_ip": "10.44.0.22"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["cluster_refresh"]["router"], "router");
    assert_eq!(reply["meta"]["cluster_refresh"]["probed"], 1);
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!([])
    );
    let steps = membership_steps(&s, before);
    // The hub accepted the peer's new address before the Router took it as an upstream.
    let accepted = steps
        .iter()
        .position(|run| {
            run.kind == action::VPN_CONVERGE
                && run.params["peers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|p| p["name"] == "joining" && p["address"] == "10.44.0.22")
        })
        .expect("the hub accepted the new address");
    let probed = steps
        .iter()
        .position(|run| run.node == "router" && run.kind == action::CLUSTER_ROUTER_PROBE)
        .expect("the Router probed the new upstream");
    let configured = steps
        .iter()
        .position(|run| run.node == "router" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
        .expect("the Router took the new upstream");
    // Hub, then probe, then configure: the Router proxies only to an upstream it reached.
    assert!(accepted < probed && probed < configured, "{steps:?}");
    let router_steps: Vec<_> = steps
        .iter()
        .filter(|run| run.kind != action::VPN_CONVERGE)
        .collect();
    assert!(
        router_steps.iter().all(|run| run.node == "router"),
        "{steps:?}"
    );
    assert_eq!(
        router_steps
            .iter()
            .map(|run| run.kind.as_str())
            .collect::<Vec<_>>(),
        [
            action::CLUSTER_ROUTER_PROBE,
            action::CLUSTER_CADDY_CONFIGURE
        ],
    );
    assert_eq!(
        probe_targets(router_steps[0]),
        [("joining.prod", "10.44.0.22:443")]
    );
    // Only the moved owner's upstream changed: the other owner's site and the Router's sources stay.
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "joining.prod"), "10.44.0.22:443");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.11:443");
    assert_eq!(config["router_sources"], initial["router_sources"]);
    let mut expected = initial.clone();
    for proxy in expected["proxies"].as_array_mut().unwrap() {
        if proxy["domain"] == "joining.prod" {
            proxy["upstream"] = json!("10.44.0.22:443");
        }
    }
    assert_eq!(config, expected);
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_none()
    );
    vpn_settled().await;
    let zone = hub_zone(&s);
    assert_eq!(zone["requesters"]["10.44.0.22"], "joining", "{zone}");
    assert!(zone["requesters"].get("10.44.0.12").is_none(), "{zone}");
    assert_eq!(zone["records"]["existing.prod"], Value::Null);
    assert_eq!(zone["suffixes"]["prod"], "10.44.0.10");
}

#[laravel::test(app = router_agent)]
async fn a_failed_hub_update_keeps_the_router_and_the_same_request_retries_it(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    wireguard_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let initial = last_config(&s, "router");

    // The hub refuses the new address: the address stays saved, the Router keeps its upstream and is not probed.
    *REFUSE_HUB_PEER.lock().unwrap() = Some("10.44.0.23");
    let body = json!({"wireguard_ip": "10.44.0.23"});
    let before = agent.runs().len();
    let revoked = revocations("joining");
    let (status, reply) = patch_node(&s, "joining", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    assert_eq!(revocations("joining"), revoked + 1);
    let node = db::get_node("joining").await.unwrap().unwrap();
    assert_eq!(node.wireguard_ip.as_deref(), Some("10.44.0.23"));
    let pending = db::clusters::lan_refresh("joining").await.unwrap().unwrap();
    assert!(pending.obsolete.is_empty(), "{pending:?}");
    vpn_settled().await;
    assert!(
        membership_steps(&s, before)
            .iter()
            .all(|run| run.kind == action::VPN_CONVERGE),
        "the Router waits for the hub"
    );
    assert_eq!(last_config(&s, "router"), initial);

    // The hub recovers: the same request converges without revoking the identity again.
    *REFUSE_HUB_PEER.lock().unwrap() = None;
    let (status, reply) = patch_node(&s, "joining", body.clone()).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["skipped"], "node.unchanged");
    assert_eq!(reply["meta"]["cluster_refresh"]["probed"], 1);
    assert_eq!(revocations("joining"), revoked + 1);
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "joining.prod"), "10.44.0.23:443");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.11:443");
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_none()
    );

    // Once converged, the same request is a plain no-op.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "joining", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"], json!({"skipped": "node.unchanged"}));
    assert!(membership_steps(&s, before).is_empty());
}

#[laravel::test(app = router_agent)]
async fn wireguard_and_lan_changes_converge_together(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    macos("existing", 5).await;
    let refresh = |reply: &Value| reply["meta"]["cluster_refresh"]["removed_sources"].clone();

    // Replace both: the LAN address stays the upstream, and only the old LAN address is an obsolete source.
    let (status, reply) = patch_node(
        &s,
        "existing",
        json!({"lan_ip": "192.168.6.21", "wireguard_ip": "10.44.0.24"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(refresh(&reply), json!(["192.168.6.11"]));
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.21:443");
    assert_eq!(upstream(&config, "joining.prod"), "192.168.6.12:443");
    assert!(!sources(&config).contains(&"10.44.0.11"), "{config}");

    // Clear the LAN address while setting a first WireGuard address: the new WireGuard address is the fallback.
    db::vpn::set_wireguard_ip("existing", None).await.unwrap();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "cluster.lan_ip_required");
    let (status, reply) = patch_node(
        &s,
        "existing",
        json!({"lan_ip": null, "wireguard_ip": "10.44.0.31"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(refresh(&reply), json!(["192.168.6.21"]));
    assert!(
        reply["meta"]["cluster_refresh"]["hub"].is_object(),
        "{reply}"
    );
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), "10.44.0.31:443");
    assert_eq!(upstream(&config, "joining.prod"), "192.168.6.12:443");
    assert!(!sources(&config).contains(&"192.168.6.21"), "{config}");
    vpn_settled().await;
    let zone = hub_zone(&s);
    assert_eq!(zone["requesters"]["10.44.0.31"], "existing", "{zone}");
    assert!(zone["overrides"].get("existing").is_none(), "{zone}");

    // Add a LAN address with another WireGuard change: the LAN address is the upstream again.
    let (status, reply) = patch_node(
        &s,
        "existing",
        json!({"lan_ip": "192.168.6.41", "wireguard_ip": "10.44.0.32"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(refresh(&reply), json!([]));
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.41:443");
    assert_eq!(sources(&config), ["10.44.0.0/24"]);
    vpn_settled().await;
    let zone = hub_zone(&s);
    assert_eq!(zone["requesters"]["10.44.0.32"], "existing", "{zone}");
    assert!(zone["requesters"].get("10.44.0.31").is_none(), "{zone}");
    assert_eq!(zone["suffixes"]["prod"], "10.44.0.10", "{zone}");
    assert_eq!(zone["overrides"], json!({}), "{zone}");

    // A WireGuard-only change with an unchanged LAN upstream needs no Router refresh.
    let before = s.bus.agent().unwrap().runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"wireguard_ip": "10.44.0.33"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply.get("meta").is_none(), "{reply}");
    vpn_settled().await;
    assert!(
        membership_steps(&s, before)
            .iter()
            .all(|run| run.kind == orbit_proto::action::VPN_CONVERGE)
    );
}

#[laravel::test(app = router_agent)]
async fn a_revocation_failure_saves_nothing_and_a_refresh_failure_retries_without_revoking_again(
    app: Application,
) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    wireguard_owner_cluster(&s).await;
    let initial = last_config(&s, "router");

    // Revocation fails before the transaction: nothing is saved and no refresh is recorded.
    FAIL_REVOKE.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, reply) = patch_node(&s, "joining", json!({"wireguard_ip": "10.44.0.25"})).await;
    FAIL_REVOKE.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "node_access.revoke_failed",
        "{reply}"
    );
    let node = db::get_node("joining").await.unwrap().unwrap();
    assert_eq!(node.wireguard_ip.as_deref(), Some("10.44.0.12"));
    assert_eq!(node.lan_ip, None);
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(last_config(&s, "router"), initial);

    // The Router cannot reach the new upstream: the address stays saved and the refresh pending.
    *REFUSE_UPSTREAM.lock().unwrap() = Some("10.44.0.25:443");
    let body = json!({"wireguard_ip": "10.44.0.25"});
    let revoked = revocations("joining");
    let (status, reply) = patch_node(&s, "joining", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    assert_eq!(revocations("joining"), revoked + 1);
    assert_eq!(
        db::get_node("joining")
            .await
            .unwrap()
            .unwrap()
            .wireguard_ip
            .as_deref(),
        Some("10.44.0.25")
    );
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        upstream(&last_config(&s, "router"), "existing.prod"),
        "192.168.6.11:443"
    );

    // The same request converges without a second revocation.
    let (status, reply) = patch_node(&s, "joining", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["cluster_refresh"]["probed"], 1);
    assert_eq!(revocations("joining"), revoked + 1);
    assert_eq!(
        upstream(&last_config(&s, "router"), "joining.prod"),
        "10.44.0.25:443"
    );
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_none()
    );
}

/// The Router configurations sent to `router` since `before`.
fn router_configs(steps: &[crate::bus::fake::Run]) -> Vec<&Value> {
    steps
        .iter()
        .filter(|run| {
            run.node == "router" && run.kind == orbit_proto::action::CLUSTER_CADDY_CONFIGURE
        })
        .map(|run| &run.params["config"])
        .collect()
}

#[laravel::test(app = router_agent)]
async fn a_failed_upstream_probe_keeps_the_previous_upstream_through_live_rebuilds(
    app: Application,
) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    wireguard_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let initial = last_config(&s, "router");

    // The hub accepts the new WireGuard address, but the Router cannot reach the new upstream: the probe runs before
    // any configure, so the Router is sent nothing and both owners keep their upstreams.
    *REFUSE_UPSTREAM.lock().unwrap() = Some("10.44.0.25:443");
    let body = json!({"wireguard_ip": "10.44.0.25"});
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "joining", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    let steps = membership_steps(&s, before);
    let router_steps: Vec<_> = steps
        .iter()
        .filter(|run| run.node == "router")
        .map(|run| run.kind.as_str())
        .collect();
    assert_eq!(router_steps, [action::CLUSTER_ROUTER_PROBE], "{steps:?}");
    let probe = steps
        .iter()
        .find(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        .unwrap();
    assert_eq!(probe_targets(probe), [("joining.prod", "10.44.0.25:443")]);
    assert_eq!(last_config(&s, "router"), initial);
    let pending = db::clusters::lan_refresh("joining").await.unwrap().unwrap();
    assert_eq!(pending.applied_upstream.as_deref(), Some("10.44.0.12:443"));
    assert_eq!(
        db::get_node("joining")
            .await
            .unwrap()
            .unwrap()
            .wireguard_ip
            .as_deref(),
        Some("10.44.0.25")
    );

    // An unrelated Route publication rebuilds the Router: the failed member keeps its previous upstream.
    let before = agent.runs().len();
    private_route(&s, "existing", "second.prod").await;
    let configs = router_configs(&agent.runs()[before..])
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    assert!(!configs.is_empty());
    for config in &configs {
        assert_eq!(
            upstream(config, "joining.prod"),
            "10.44.0.12:443",
            "{config}"
        );
        assert_eq!(
            upstream(config, "existing.prod"),
            "192.168.6.11:443",
            "{config}"
        );
    }
    assert_eq!(
        upstream(&last_config(&s, "router"), "second.prod"),
        "192.168.6.11:443"
    );

    // Another member's refresh rebuilds the Router too: it moves only its own upstream.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", json!({"lan_ip": "192.168.6.21"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let steps = membership_steps(&s, before);
    for config in router_configs(&steps) {
        assert_eq!(
            upstream(config, "joining.prod"),
            "10.44.0.12:443",
            "{config}"
        );
        assert_eq!(
            upstream(config, "existing.prod"),
            "192.168.6.21:443",
            "{config}"
        );
    }
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_some()
    );

    // Once the new upstream is reachable, the same request probes it, then configures it, and converges.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "joining", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let steps = membership_steps(&s, before);
    let router_steps: Vec<_> = steps.iter().filter(|run| run.node == "router").collect();
    assert_eq!(
        router_steps
            .iter()
            .map(|run| run.kind.as_str())
            .collect::<Vec<_>>(),
        [
            action::CLUSTER_ROUTER_PROBE,
            action::CLUSTER_CADDY_CONFIGURE
        ],
        "{steps:?}"
    );
    assert_eq!(
        probe_targets(router_steps[0]),
        [("joining.prod", "10.44.0.25:443")]
    );
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "joining.prod"), "10.44.0.25:443");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.21:443");
    assert_eq!(upstream(&config, "second.prod"), "192.168.6.21:443");
    assert!(
        db::clusters::lan_refresh("joining")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = router_agent)]
async fn a_lan_retry_probes_before_it_configures_the_router(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let agent = s.bus.agent().unwrap();

    // The new address passes its pre-commit probe and is saved, but the Router refuses its configuration: the
    // refresh stays pending with the upstream the Router last applied.
    *REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap() = Some("192.168.6.51:443");
    let body = json!({"lan_ip": "192.168.6.51"});
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    let pending = db::clusters::lan_refresh("existing")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.applied_upstream.as_deref(),
        Some("192.168.6.11:443")
    );
    assert_eq!(pending.obsolete, ["192.168.6.11"]);

    // The member's firewall now refuses the Router at the new address: the retry probes first and sends the Router
    // no configure, so it keeps proxying the member at the address it last applied.
    *REFUSE_UPSTREAM.lock().unwrap() = Some("192.168.6.51:443");
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    let steps = membership_steps(&s, before);
    assert_eq!(
        steps
            .iter()
            .map(|run| (run.node.as_str(), run.kind.as_str()))
            .collect::<Vec<_>>(),
        [("router", action::CLUSTER_ROUTER_PROBE)],
        "{steps:?}"
    );
    assert_eq!(
        probe_targets(&steps[0]),
        [("existing.prod", "192.168.6.51:443")]
    );
    let pending = db::clusters::lan_refresh("existing")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        pending.applied_upstream.as_deref(),
        Some("192.168.6.11:443")
    );
    assert_eq!(
        db::get_node("existing")
            .await
            .unwrap()
            .unwrap()
            .lan_ip
            .as_deref(),
        Some("192.168.6.51")
    );

    // A Route publication and another member's refresh keep the previous upstream and still admit the old source.
    private_route(&s, "joining", "second.prod").await;
    let config = last_config(&s, "router");
    assert_eq!(
        upstream(&config, "existing.prod"),
        "192.168.6.11:443",
        "{config}"
    );
    assert_eq!(
        upstream(&config, "joining.prod"),
        "192.168.6.12:443",
        "{config}"
    );
    assert_eq!(
        upstream(&config, "second.prod"),
        "192.168.6.12:443",
        "{config}"
    );
    assert!(sources(&config).contains(&"192.168.6.11"), "{config}");
    let (status, reply) = patch_node(&s, "joining", json!({"lan_ip": "192.168.6.32"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let config = last_config(&s, "router");
    assert_eq!(
        upstream(&config, "existing.prod"),
        "192.168.6.11:443",
        "{config}"
    );
    assert_eq!(
        upstream(&config, "joining.prod"),
        "192.168.6.32:443",
        "{config}"
    );

    // Reachable again: the retry probes, configures, records the new upstream as applied, and converges.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "existing", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["meta"]["cluster_refresh"]["probed"], 1);
    let steps = membership_steps(&s, before);
    assert_eq!(
        steps
            .iter()
            .map(|run| (run.node.as_str(), run.kind.as_str()))
            .collect::<Vec<_>>(),
        [
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    assert_eq!(
        probe_targets(&steps[0]),
        [("existing.prod", "192.168.6.51:443")]
    );
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), "192.168.6.51:443");
    assert_eq!(upstream(&config, "joining.prod"), "192.168.6.32:443");
    assert!(!sources(&config).contains(&"192.168.6.11"), "{config}");
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = router_agent)]
async fn live_wireguard_changes_keep_every_other_refusal(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    crate::api::tests::record_serving().await;
    wireguard_owner_cluster(&s).await;
    let wireguard =
        |node: &'static str| async move { db::get_node(node).await.unwrap().unwrap().wireguard_ip };
    let refused = async |node: &str, body: Value, code: &str| {
        let (status, reply) = patch_node(&s, node, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{node}: {reply}");
        assert_eq!(reply["error"]["code"], code, "{node}: {reply}");
        assert!(db::clusters::lan_refresh(node).await.unwrap().is_none());
    };
    let required = "cluster.router_change_required";

    // An agent-managed Linux member and the serving host.
    refused(
        "existing",
        json!({"wireguard_ip": "10.44.0.40"}),
        "node.wireguard_ip_managed",
    )
    .await;
    refused(
        crate::api::tests::SERVING_NODE,
        json!({"wireguard_ip": "10.44.0.40"}),
        "node.serving_host",
    )
    .await;
    // An address another node holds.
    let (status, reply) = patch_node(&s, "joining", json!({"wireguard_ip": "10.44.0.11"})).await;
    assert!(status.is_client_error(), "{reply}");
    assert_eq!(wireguard("existing").await.as_deref(), Some("10.44.0.11"));
    // The active Router itself, even when it is otherwise eligible.
    macos("router", 6).await;
    refused("router", json!({"wireguard_ip": "10.44.0.40"}), required).await;
    assert_eq!(wireguard("router").await.as_deref(), Some("10.44.0.10"));
    // A Caddy port change alongside.
    refused(
        "joining",
        json!({"wireguard_ip": "10.44.0.40", "settings": {"caddy_https_port": 8443}}),
        required,
    )
    .await;
    // An unfinished Router change.
    let now = Utc::now();
    clusters::set_router(
        1,
        Some("router"),
        Some("staging"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    refused("joining", json!({"wireguard_ip": "10.44.0.40"}), required).await;
    clusters::set_router(
        1,
        Some("router"),
        Some("active"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    // Direct mode.
    clusters::set_routing(1, clusters::Mode::Direct, None, None, None, now)
        .await
        .unwrap();
    refused("joining", json!({"wireguard_ip": "10.44.0.40"}), required).await;
    assert_eq!(wireguard("joining").await.as_deref(), Some("10.44.0.12"));
}

#[laravel::test(app = router_agent)]
async fn failed_post_commit_lan_refresh_still_queues_vpn_converge_and_retry_converges(
    app: Application,
) {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    for (name, byte) in [("router", 10u8), ("existing", 11u8), ("joining", 12u8)] {
        db::node_settings::set_wireguard_key(name, &STANDARD.encode([byte; 32]))
            .await
            .unwrap();
    }
    let vpn_ops = || async {
        db::list_operations(
            &db::OperationFilter {
                node: None,
                kind: Some("vpn.converge"),
                status: None,
                before: None,
            },
            100,
        )
        .await
        .unwrap()
        .len()
    };

    let before_ops = vpn_ops().await;
    *REFUSE_ROUTER_CONFIGURE_FOR_UPSTREAM.lock().unwrap() = Some("192.168.6.51:443");
    let body = json!({"lan_ip": "192.168.6.51"});
    let (status, reply) = patch_node(&s, "existing", body.clone()).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "cluster.member_refresh_failed",
        "{reply}"
    );
    let after_fail_ops = vpn_ops().await;
    assert!(
        after_fail_ops > before_ops,
        "vpn.converge must be queued immediately after commit even when cluster_refresh fails"
    );
    let (vpn_status, vpn_reply) = call(&s, Method::GET, "/api/v1/vpn", None).await;
    assert_eq!(vpn_status, StatusCode::OK, "{vpn_reply}");
    let router_lan_peers = vpn_reply["data"]["lan_peers"]["router"]
        .as_array()
        .expect("router lan_peers");
    assert!(
        router_lan_peers
            .iter()
            .any(|p| p["name"] == "existing" && p["endpoint"] == "192.168.6.51:51820"),
        "GET /api/v1/vpn must expose the new LAN endpoint after commit: {vpn_reply}"
    );

    // Repeating the same request retries the Cluster refresh and queues VPN convergence too.
    let (status, reply) = patch_node(&s, "existing", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let after_retry_ops = vpn_ops().await;
    assert!(
        after_retry_ops > after_fail_ops,
        "lan_retry must also queue vpn.converge"
    );
    let converged = last_config(&s, "router");
    assert_eq!(upstream(&converged, "existing.prod"), "192.168.6.51:443");
    assert!(
        !sources(&converged).contains(&"192.168.6.11"),
        "{converged}"
    );
    assert!(
        db::clusters::lan_refresh("existing")
            .await
            .unwrap()
            .is_none()
    );
}

#[laravel::test(app = router_agent)]
async fn removing_app_prod_member_from_no_dns_cluster_republishes_zone_suffix(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    let now = Utc::now();
    for (name, wg, lan, role) in [
        ("vpn", "10.44.0.1", None, "vpn"),
        ("router", "10.44.0.10", Some("192.168.6.10"), "ingress"),
        ("app", "10.44.0.11", Some("192.168.6.11"), "app-prod"),
    ] {
        node(name, lan).await;
        db::vpn::set_wireguard_ip(name, Some(wg.parse().unwrap()))
            .await
            .unwrap();
        db::set_role(name, role, "active", now).await.unwrap();
        if role == "vpn" {
            db::set_role(name, "dns", "active", now).await.unwrap();
        }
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
    // Active Router Cluster with no TLD and no private routes.
    assert_eq!(create(&s, json!({"name": "NoDns"})).await["id"], 1);
    for member in ["router", "app"] {
        clusters::add_member(1, member, now).await.unwrap();
    }
    let op = router_operation(
        &s,
        Method::PUT,
        "/api/v1/clusters/1/router/router",
        None,
        "cluster.router_set",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/activate",
        None,
        "cluster.activate",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let (status, reply) = call(&s, Method::POST, "/api/v1/vpn/converge", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(
        zone_answer(&s).await["suffixes"].get("app").is_none(),
        "an active app-prod Cluster member has no standalone <name> suffix"
    );

    // Removing the app-prod member from the no-DNS Cluster republishes the private DNS zone
    // so the member's <name> suffix is answered again.
    let before = agent.runs().len();
    let op = router_operation(
        &s,
        Method::DELETE,
        "/api/v1/clusters/1/nodes/app",
        Some(json!({"force": true})),
        "cluster.node_remove",
    )
    .await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs();
    let published = runs[before..]
        .iter()
        .find(|run| run.kind == action::VPN_CONVERGE)
        .expect("node_remove_job must republish the private DNS zone even without Cluster DNS");
    assert_eq!(published.params["dns"]["suffixes"]["app"], "10.44.0.11");
    assert_eq!(zone_answer(&s).await["suffixes"]["app"], "10.44.0.11");
}

/// `two_owner_cluster` with a Router-owned Route outside the Cluster TLD: the Router serves the exact name
/// `shop.orbit` itself, beside the remote owners' `existing.prod` and `joining.prod`.
async fn router_lan_cluster(s: &TestState) {
    two_owner_cluster(s).await;
    private_route(s, "router", "shop.orbit").await;
}

/// The Router sources each remote Route owner admits in its last Cluster configuration.
fn owner_sources(s: &TestState) -> Vec<Vec<String>> {
    ["existing", "joining"]
        .into_iter()
        .map(|owner| member_sources(&last_config(s, owner)))
        .collect()
}

fn member_sources(config: &Value) -> Vec<String> {
    config["member_sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ip| ip.as_str().unwrap().to_owned())
        .collect()
}

/// Both remote Route owners admitting exactly `sources`.
fn both(sources: &[&str]) -> Vec<Vec<String>> {
    let sources: Vec<String> = sources.iter().map(|ip| (*ip).to_owned()).collect();
    vec![sources.clone(), sources]
}

/// The Cluster agent steps after `before`, without peer-only hub updates: a hub update here carries private DNS.
fn cutover_steps(s: &TestState, before: usize) -> Vec<crate::bus::fake::Run> {
    membership_steps(s, before)
        .into_iter()
        .filter(|run| {
            run.kind != orbit_proto::action::VPN_CONVERGE || run.params["dns"].is_object()
        })
        .collect()
}

fn kinds(steps: &[crate::bus::fake::Run]) -> Vec<(&str, &str)> {
    steps
        .iter()
        .map(|run| (run.node.as_str(), run.kind.as_str()))
        .collect()
}

async fn router_change() -> Option<db::clusters::RouterLanChange> {
    db::clusters::router_lan_change(1).await.unwrap()
}

/// The Cluster still has its one active Router, which never retired.
async fn assert_router_kept() {
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert_eq!(cluster.state, clusters::State::Active);
    assert!(cluster.retiring_router.is_none());
}

/// The Router's own configuration proxies the remote owners at `upstreams` and keeps serving its own name.
fn assert_router_upstreams(config: &Value, upstreams: [&str; 2]) {
    assert_eq!(upstream(config, "existing.prod"), upstreams[0], "{config}");
    assert_eq!(upstream(config, "joining.prod"), upstreams[1], "{config}");
    assert_eq!(upstream(config, "shop.orbit"), Value::Null, "{config}");
}

#[laravel::test(app = router_agent)]
async fn lan_dns_override_gone_router_updates_upstreams_without_dns_or_grace(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let before = s.bus.agent().unwrap().runs().len();
    let (status, reply) = crate::operations::clusters::NO_DNS_GRACE
        .scope((), patch_node(&s, "router", json!({"lan_ip": null})))
        .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["meta"]["cluster_refresh"].get("dns"),
        Some(&Value::Null)
    );
    assert_router_upstreams(
        &last_config(&s, "router"),
        ["10.44.0.11:443", "10.44.0.12:443"],
    );
    assert!(
        cutover_steps(&s, before)
            .iter()
            .all(|run| run.kind != orbit_proto::action::VPN_CONVERGE)
    );
}

#[laravel::test(app = router_agent)]
async fn lan_dns_override_gone_zone_matches_wireguard_answers(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let zone = zone_answer(&s).await;
    assert_eq!(zone["records"]["shop.orbit"], "10.44.0.10");
    assert_eq!(zone["suffixes"]["existing.orbit"], "10.44.0.11");
    assert_eq!(zone["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(zone["overrides"], json!({}));
    for node in ["existing", "joining", "router"] {
        let (status, reply) = patch_node(&s, node, json!({"lan_ip": null})).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
    }
    assert_eq!(
        serde_json::to_vec(&zone).unwrap(),
        serde_json::to_vec(&zone_answer(&s).await).unwrap()
    );
}

#[laravel::test(app = router_agent)]
async fn lan_dns_override_gone_pending_dns_cutover_does_not_block_next_change(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    db::sql(
        r#"INSERT INTO cluster_router_lan_changes
        (cluster_id, node, obsolete, published_lan, dns_published, created_at)
        VALUES (1, (SELECT id FROM nodes WHERE name = 'router'), '["192.168.5.10"]', '192.168.5.10', 0, CURRENT_TIMESTAMP)"#,
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let before = s.bus.agent().unwrap().runs().len();
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip":"192.168.7.10"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        reply["meta"]["cluster_refresh"]["removed_sources"],
        json!(["192.168.5.10", "192.168.6.10"])
    );
    assert!(router_change().await.is_none());
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.10"]));
    assert!(
        cutover_steps(&s, before)
            .iter()
            .all(|run| run.kind != orbit_proto::action::VPN_CONVERGE)
    );
}
#[laravel::test(app = router_agent)]
async fn the_active_router_replaces_its_lan_address_while_the_cluster_stays_active(
    app: Application,
) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.6.10"]));

    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": "192.168.7.10"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(reply["data"]["lan_ip"], "192.168.7.10");
    let refresh = &reply["meta"]["cluster_refresh"];
    assert_eq!(refresh["router"], "router");
    assert_eq!(refresh["removed_sources"], json!(["192.168.6.10"]));
    let steps = cutover_steps(&s, before);
    assert_eq!(
        kinds(&steps),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    // 1. Both remote owners admit exactly the old and the new Router address beside its WireGuard address.
    for step in &steps[..2] {
        assert_eq!(
            member_sources(&step.params["config"]),
            ["10.44.0.10", "192.168.6.10", "192.168.7.10"]
        );
    }
    // The Router keeps its upstreams and admits WireGuard clients.
    let config = &steps[2].params["config"];
    assert_eq!(sources(config), ["10.44.0.0/24"]);
    assert_router_upstreams(config, ["192.168.6.11:443", "192.168.6.12:443"]);
    // Only the WireGuard listener serves clients. Upstream probes check the current sources.
    let probes = steps[3].params["probes"].as_array().unwrap();
    assert!(
        probes.iter().all(|probe| !probe["address"]
            .as_str()
            .unwrap()
            .starts_with("192.168.6.10")),
        "{probes:?}"
    );
    for domain in ["existing.prod", "joining.prod", "shop.orbit"] {
        assert!(probe_targets(&steps[3]).contains(&(domain, "10.44.0.10:443")));
        assert!(!probe_targets(&steps[3]).contains(&(domain, "192.168.7.10:443")));
    }
    for probe in probes
        .iter()
        .filter(|p| p["address"] == "192.168.6.11:443" || p["address"] == "192.168.6.12:443")
    {
        assert_eq!(
            probe["allowed_sources"],
            json!(["10.44.0.10", "192.168.7.10"])
        );
    }
    // 3. The DNS zone keeps answering the Router's WireGuard address for every requester (no LAN overrides).
    let dns = zone_answer(&s).await;
    assert_eq!(dns["suffixes"]["prod"], "10.44.0.10", "{dns}");
    assert_eq!(dns["records"]["shop.orbit"], "10.44.0.10", "{dns}");
    assert_eq!(dns["overrides"], json!({}), "{dns}");
    // After probes pass, the owners admit only the current addresses.
    for step in &steps[4..] {
        assert_eq!(
            member_sources(&step.params["config"]),
            ["10.44.0.10", "192.168.7.10"]
        );
    }
    assert_eq!(refresh["dns"], Value::Null);
    assert!(router_change().await.is_none());
    assert_router_kept().await;
    // The Router was never withdrawn or given a member configuration.
    assert!(
        steps
            .iter()
            .filter(|run| run.node == "router" && run.kind == action::CLUSTER_CADDY_CONFIGURE)
            .all(|run| !run.params["config"].is_null()
                && run.params["config"]["member_sources"] == json!([]))
    );
}

#[laravel::test(app = router_agent)]
async fn the_active_router_clears_and_sets_its_lan_address(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let agent = s.bus.agent().unwrap();

    // Clear the Router LAN address to use WireGuard upstreams.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert!(reply["data"]["lan_ip"].is_null());
    let steps = cutover_steps(&s, before);
    assert_eq!(
        kinds(&steps),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    assert_eq!(
        member_sources(&steps[0].params["config"]),
        ["10.44.0.10", "192.168.6.10"]
    );
    assert_router_upstreams(
        &steps[2].params["config"],
        ["10.44.0.11:443", "10.44.0.12:443"],
    );
    let targets = probe_targets(&steps[3]);
    assert!(
        targets.contains(&("existing.prod", "10.44.0.11:443")),
        "{targets:?}"
    );
    assert!(
        targets.contains(&("joining.prod", "10.44.0.12:443")),
        "{targets:?}"
    );
    assert!(
        targets.contains(&("shop.orbit", "10.44.0.10:443")),
        "{targets:?}"
    );
    assert!(
        targets
            .iter()
            .all(|(_, address)| !address.starts_with("192.168.")),
        "{targets:?}"
    );
    let dns = zone_answer(&s).await;
    assert_eq!(dns["suffixes"]["prod"], "10.44.0.10", "{dns}");
    assert_eq!(dns["records"]["shop.orbit"], "10.44.0.10", "{dns}");
    assert!(
        dns["overrides"].as_object().is_none_or(|o| o.is_empty()),
        "{dns}"
    );
    assert_eq!(owner_sources(&s), both(&["10.44.0.10"]));
    assert!(router_change().await.is_none());
    assert_router_kept().await;

    // Set: LAN upstreams come back; DNS keeps answering the Router's WireGuard address.
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": "192.168.6.10"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let steps = cutover_steps(&s, before);
    assert_eq!(
        member_sources(&steps[0].params["config"]),
        ["10.44.0.10", "192.168.6.10"]
    );
    assert_router_upstreams(
        &last_config(&s, "router"),
        ["192.168.6.11:443", "192.168.6.12:443"],
    );
    assert_eq!(zone_answer(&s).await["records"]["shop.orbit"], "10.44.0.10");
    assert_eq!(zone_answer(&s).await["overrides"], json!({}));
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.6.10"]));
    assert!(router_change().await.is_none());
    assert_router_kept().await;
}

#[laravel::test(app = router_agent)]
async fn the_router_keeps_its_lan_address_while_an_owner_has_no_wireguard_fallback(
    app: Application,
) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    db::vpn::set_wireguard_ip("joining", None).await.unwrap();
    let before = s.bus.agent().unwrap().runs().len();
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": null})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{reply}");
    assert_eq!(reply["error"]["code"], "cluster.lan_ip_required", "{reply}");
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("joining")
    );
    let router = db::get_node("router").await.unwrap().unwrap();
    assert_eq!(router.lan_ip.as_deref(), Some("192.168.6.10"));
    assert!(router_change().await.is_none());
    assert!(cutover_steps(&s, before).is_empty());
    // A replacement keeps the owners' LAN upstreams, so it needs no fallback.
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": "192.168.7.10"})).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
}

#[laravel::test(app = router_agent)]
async fn failed_router_lan_cutovers_restore_and_the_same_request_retries_them(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    let refresh_failed = |status: StatusCode, reply: &Value| {
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
        assert_eq!(
            reply["error"]["code"], "cluster.member_refresh_failed",
            "{reply}"
        );
    };

    // Partial staging: one owner refuses the staged sources. The address stays saved, nothing is published, no owner
    // is opened, and the retry finishes.
    *REFUSE_MEMBER_SOURCES.lock().unwrap() = Some(("joining", 3));
    let body = json!({"lan_ip": "192.168.7.10"});
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", body.clone()).await;
    refresh_failed(status, &reply);
    let pending = router_change().await.unwrap();
    assert_eq!(pending.obsolete, ["192.168.6.10"]);
    assert_eq!(
        db::get_node("router")
            .await
            .unwrap()
            .unwrap()
            .lan_ip
            .as_deref(),
        Some("192.168.7.10")
    );
    // `existing` took the staged sources and `joining` refused them, keeping what it admitted before. Nothing was
    // opened, and the Router and DNS were not touched.
    assert_eq!(
        kinds(&cutover_steps(&s, before)),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    assert_eq!(
        owner_sources(&s),
        both(&["10.44.0.10", "192.168.6.10", "192.168.7.10"])
    );
    assert_router_kept().await;
    let (status, reply) = patch_node(&s, "router", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.10"]));
    assert!(router_change().await.is_none());

    // A failed WireGuard listener probe leaves the change pending.
    listeners
        .lock()
        .unwrap()
        .push(("router", "10.44.0.10:443", Listener::Unavailable));
    let body = json!({"lan_ip": "192.168.7.20"});
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", body.clone()).await;
    refresh_failed(status, &reply);
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("10.44.0.10:443: timed out"),
        "{reply}"
    );
    assert!(
        cutover_steps(&s, before)
            .iter()
            .all(|run| run.kind != action::VPN_CONVERGE)
    );
    assert_eq!(
        owner_sources(&s),
        both(&["10.44.0.10", "192.168.7.10", "192.168.7.20"])
    );
    *listeners.lock().unwrap() = vec![("router", "10.44.0.10:443", Listener::Serves)];
    let (status, reply) = patch_node(&s, "router", body).await;
    listeners.lock().unwrap().clear();
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.20"]));

    // A partial cleanup leaves the whole refresh retryable.
    *REFUSE_MEMBER_SOURCES.lock().unwrap() = Some(("joining", 2));
    let body = json!({"lan_ip": "192.168.7.40"});
    let (status, reply) = patch_node(&s, "router", body.clone()).await;
    refresh_failed(status, &reply);
    assert_eq!(router_change().await.unwrap().obsolete, ["192.168.7.20"]);
    // `joining` refused the current-only sources: it still admits the staged ones until the retry.
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.40"]));
    let before = agent.runs().len();
    let (status, reply) = patch_node(&s, "router", body).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(
        kinds(&cutover_steps(&s, before)),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.40"]));
    assert!(router_change().await.is_none());
    assert_router_kept().await;
}

#[laravel::test(app = router_agent)]
async fn a_hub_restart_finishes_an_interrupted_router_lan_cutover(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let agent = s.bus.agent().unwrap();
    // The previous Hub stopped after saving the change.
    let now = Utc::now();
    db::sql("UPDATE nodes SET lan_ip = '192.168.7.10' WHERE name = 'router'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    db::clusters::record_router_lan_change(
        1,
        "router",
        Some("192.168.6.10"),
        Some("192.168.7.10"),
        now,
    )
    .await
    .unwrap();

    let before = agent.runs().len();
    crate::operations::clusters::resume_router_lan_changes(crate::AppState::clone(&s)).await;
    let steps = cutover_steps(&s, before);
    assert_eq!(
        kinds(&steps),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ],
        "{steps:?}"
    );
    assert_eq!(zone_answer(&s).await["suffixes"]["prod"], "10.44.0.10");
    assert_eq!(zone_answer(&s).await["overrides"], json!({}));
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.10"]));
    assert!(router_change().await.is_none());
    assert_router_kept().await;

    // An older Hub marked DNS published. Recovery still configures and probes the Router.
    db::sql("UPDATE nodes SET lan_ip = '192.168.7.20' WHERE name = 'router'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    db::clusters::record_router_lan_change(
        1,
        "router",
        Some("192.168.7.10"),
        Some("192.168.7.20"),
        now,
    )
    .await
    .unwrap();
    db::sql("UPDATE cluster_router_lan_changes SET dns_published = 1, published_lan = '192.168.7.20' WHERE cluster_id = 1").unwrap().statement()
        .await
        .unwrap();
    let before = agent.runs().len();
    crate::operations::clusters::resume_router_lan_changes(crate::AppState::clone(&s)).await;
    assert_eq!(
        kinds(&cutover_steps(&s, before)),
        [
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_CADDY_CONFIGURE),
            ("router", action::CLUSTER_ROUTER_PROBE),
            ("existing", action::CLUSTER_CADDY_CONFIGURE),
            ("joining", action::CLUSTER_CADDY_CONFIGURE),
        ]
    );
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.20"]));
    assert!(router_change().await.is_none());
}

#[laravel::test(app = router_agent)]
async fn a_full_router_apply_ends_an_unfinished_router_lan_change(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    listeners
        .lock()
        .unwrap()
        .push(("router", "10.44.0.10:443", Listener::Closed));
    let (status, reply) = patch_node(&s, "router", json!({"lan_ip": "192.168.7.10"})).await;
    listeners.lock().unwrap().clear();
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{reply}");
    assert!(router_change().await.is_some());
    // Route publication meanwhile keeps the old address admitted.
    private_route(&s, "joining", "second.prod").await;
    assert_eq!(
        owner_sources(&s),
        both(&["10.44.0.10", "192.168.6.10", "192.168.7.10"])
    );

    for (path, kind) in [
        ("/api/v1/clusters/1/deactivate", "cluster.deactivate"),
        ("/api/v1/clusters/1/activate", "cluster.activate"),
    ] {
        let op = router_operation(&s, Method::POST, path, None, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert_eq!(owner_sources(&s), both(&["10.44.0.10", "192.168.7.10"]));
    assert!(router_change().await.is_none());
    assert_router_kept().await;
}

#[laravel::test(app = router_agent)]
async fn router_lan_changes_refuse_what_needs_a_router_change(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    router_lan_cluster(&s).await;
    let refused = async |body: Value, code: &str| {
        let (status, reply) = patch_node(&s, "router", body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], code, "{reply}");
        let router = db::get_node("router").await.unwrap().unwrap();
        assert_eq!(router.lan_ip.as_deref(), Some("192.168.6.10"));
        assert_eq!(router.wireguard_ip.as_deref(), Some("10.44.0.10"));
        assert!(router_change().await.is_none());
    };
    let required = "cluster.router_change_required";

    // A WireGuard change of the active Router, alone or beside a LAN change. The managed Router's agent owns its
    // address; an agentless one still needs a Router change.
    refused(
        json!({"lan_ip": "192.168.7.10", "wireguard_ip": "10.44.0.20"}),
        "node.wireguard_ip_managed",
    )
    .await;
    db::sql("UPDATE nodes SET agent = 0 WHERE name = 'router'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refused(json!({"wireguard_ip": "10.44.0.20"}), required).await;
    refused(
        json!({"lan_ip": "192.168.7.10", "wireguard_ip": "10.44.0.20"}),
        required,
    )
    .await;
    db::sql("UPDATE nodes SET agent = 1 WHERE name = 'router'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // A Caddy port change beside the LAN change.
    refused(
        json!({"lan_ip": "192.168.7.10", "settings": {"caddy_https_port": 8443}}),
        required,
    )
    .await;
    // A running Router transition.
    let now = Utc::now();
    clusters::set_router(
        1,
        Some("router"),
        Some("staging"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    refused(json!({"lan_ip": "192.168.7.10"}), required).await;
    clusters::set_router(
        1,
        Some("router"),
        Some("active"),
        None,
        clusters::State::Active,
        now,
    )
    .await
    .unwrap();
    // Direct mode.
    clusters::set_routing(1, clusters::Mode::Direct, None, None, None, now)
        .await
        .unwrap();
    refused(json!({"lan_ip": "192.168.7.10"}), required).await;
}

/// `existing` with strict access.
async fn strict_member(s: &TestState) {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let agent = s.bus.agent().unwrap();
    db::set_nats_key("existing", "synthetic-existing")
        .await
        .unwrap();
    db::record_seal_key("existing", &agent.seal_key("existing"))
        .await
        .unwrap();
    agent.keep_firewall("existing", fake::Node::default());
    fake::announce_strict(s, "existing").await;
    crate::presence::test_come_online(s, "existing", Utc::now())
        .await
        .unwrap();
    refresh(s).await;
}

/// The Router's LAN address and its WireGuard address.
const LAN: &str = "192.168.6.10";
const WIREGUARD: &str = "10.44.0.10";

/// The operator denies `source`, one of the Router's addresses, HTTPS on `existing`. Answers the rule.
async fn deny(s: &TestState, source: &str) -> i64 {
    let rule = db::firewall::NewRule {
        node: "existing",
        action: "deny",
        port: "443",
        protocol: "tcp",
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
    orbit_hub_core::firewall::exposures::refresh(s).await;
    id
}

async fn admit(s: &TestState, rule: i64) {
    db::firewall::delete(rule).await.unwrap();
    orbit_hub_core::firewall::exposures::refresh(s).await;
}

/// All that is on record for later: `<node>` for a Router that may still have its proxies, or a detached holder of the fleet
/// Mailpit, then `rule:<node>` for a node that owes its access rule. They have different authority and recoveries.
async fn pending() -> Vec<String> {
    let departures = clusters::departing_nodes().await.unwrap();
    let rules = clusters::owed_rules().await.unwrap();
    let departures = departures.into_iter().map(|(node, _)| node);
    departures
        .chain(rules.into_iter().map(|(node, _)| format!("rule:{node}")))
        .collect()
}

/// The start of a new Hub.
async fn restart(s: &TestState) {
    crate::operations::clusters::resume_departures(crate::AppState::clone(s)).await;
}

/// A public site of the Router that proxies to the member's private name. Answers its Route.
async fn front(s: &TestState, node: &str, domain: &str) -> i64 {
    public_site(s, node, domain, "https://existing.prod").await
}

async fn public_site(s: &TestState, node: &str, domain: &str, upstream: &str) -> i64 {
    let body = json!({"node": node, "domain": domain, "publication": "public",
        "upstream": upstream});
    let path = "/api/v1/routes";
    let op = router_operation(s, Method::POST, path, Some(body), "route.create").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    op["result"]["route"]["id"].as_i64().unwrap()
}

async fn route_id(domain: &str) -> i64 {
    db::routes::by_domain(domain).await.unwrap().unwrap().id
}

async fn detach_existing(s: &TestState) -> Value {
    let body = Some(json!({"force": true}));
    let path = "/api/v1/clusters/1/nodes/existing";
    router_operation(s, Method::DELETE, path, body, "cluster.node_remove").await
}

const OVER_LAN: &str = "192.168.6.11:443";
const BY_NAME: &str = "existing.prod:443";

fn dialled(caddies: &Caddies, node: &str, id: i64) -> String {
    caddies.dials(node, id).pop().unwrap().unwrap()
}

/// The zone that the `dns` holder took last.
fn served_zone(s: &TestState) -> Value {
    let runs = s.bus.agent().unwrap().runs();
    let last = runs.into_iter().rfind(carries_zone).unwrap();
    last.params["dns"].clone()
}

/// Whether the order brings the `dns` holder a zone. A peer's own order names its resolver there.
fn carries_zone(run: &crate::bus::fake::Run) -> bool {
    use orbit_proto::action;

    run.kind == action::DNS_CONVERGE
        || run.kind == action::VPN_CONVERGE && run.params["dns"].is_object()
}

/// F10: the Hub stops after a detach committed the membership and before the `dns` holder got the new zone. Clients still get the
/// Router's address, so its proxy stays through the restart, a failed publication and other Route changes. It goes only once
/// the holder took the direct answer.
#[laravel::test(app = router_agent)]
async fn an_interrupted_detach_keeps_the_proxy_until_dns_answers_directly(app: Application) {
    use crate::locks::{Key, ResourceKind};

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    let id = front(&s, "router", "live.example.test").await;
    let zones = || {
        let runs = agent.runs().into_iter();
        runs.filter(carries_zone).count()
    };
    // The publication of the detach waits for this claim, and never gets it.
    let sent = zones();
    let claim = s
        .locks
        .claim([Key::new(ResourceKind::VpnSend, "dns")], None)
        .await
        .unwrap();
    let detach = laravel::task::spawn(crate::operations::clusters::node_remove_job(
        crate::AppState::clone(&s),
        1,
        "router".into(),
        "existing".into(),
    ));
    while clusters::for_member("existing").await.unwrap().is_some() {
        tokio::task::yield_now().await;
    }
    detach.abort();
    assert!(detach.await.unwrap_err().is_cancelled());
    drop(claim);
    assert_eq!(zones(), sent);
    assert_eq!(pending().await, ["router"]);
    assert_eq!(
        zone_answer(&s).await["records"]["existing.prod"],
        "10.44.0.11"
    );

    let kept = || {
        // Neither the clients of the name nor the Router's own site lost their way.
        let config = last_config(&s, "router");
        assert_eq!(upstream(&config, "existing.prod"), OVER_LAN);
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    };
    kept();
    refuses.set(Some("dns"));
    // The desired zone names the member already, and the wait for cached answers is over. Neither is an answer of the holder.
    restart(&s).await;
    kept();
    let outside = json!({"node": "router", "domain": "other.example.test", "publication": "public",
        "upstream": "http://203.0.113.20:8080"});
    let path = "/api/v1/routes";
    let op = router_operation(&s, Method::POST, path, Some(outside), "route.create").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    kept();
    let body = Some(route_body("joining", "early.prod"));
    let op = router_operation(&s, Method::POST, path, body, "route.create").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let early = db::routes::by_domain("early.prod").await.unwrap().unwrap();
    assert_eq!(early.status, "failed");
    kept();
    assert_eq!(pending().await, ["router"]);

    refuses.set(None);
    let before = agent.runs().len();
    restart(&s).await;
    let runs = agent.runs().split_off(before);
    let answered = runs
        .iter()
        .position(|run| run.params["dns"]["records"]["existing.prod"] == "10.44.0.11");
    let withdrawn = configurations(&runs, "router").remove(0);
    assert!(answered.unwrap() < withdrawn.0);
    assert_eq!(upstream(&withdrawn.1, "existing.prod"), Value::Null);
    assert_eq!(upstream(&withdrawn.1, "joining.prod"), "192.168.6.12:443");
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
    // The member serves its name itself, to everyone who can reach it.
    let member = caddies.admits("existing", route_id("existing.prod").await);
    assert_eq!(member.last().unwrap().as_deref(), Some(&[][..]));

    let before = agent.runs().len();
    restart(&s).await;
    assert_eq!(agent.runs().len(), before, "nothing is left to do");
}

/// A Router that misses the end of a detach: the membership and DNS changed, its Caddy did not. The detach leaves that one departure on
/// record, and the rules that the nodes in `owed` have yet to confirm.
async fn detached_behind_the_router(s: &TestState, refuses: &Refuses, owed: &[&str]) {
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("router"));
    s.bus.release_held();
    let op = crate::api::tests::finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    refuses.set(None);
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert!(!cluster.nodes.contains(&"existing".to_owned()));
    let departures = clusters::departing_nodes().await.unwrap();
    assert_eq!(departures, [("router".to_owned(), 1)]);
    let rules = clusters::owed_rules().await.unwrap();
    let expected: Vec<_> = owed.iter().map(|node| ((*node).to_owned(), 1)).collect();
    assert_eq!(rules, expected);
}

/// The Router's site works by the proxy it kept, and the member denies the address it would use without. No change of the
/// Cluster's other private names may start: each would replace that proxy. Once the way is open both go through.
#[laravel::test(app = router_agent)]
async fn a_member_change_waits_until_the_router_can_let_go_of_a_detached_member(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let joining = route_id("joining.prod").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    let rule = deny(&s, WIREGUARD).await;

    let agent = s.bus.agent().unwrap();
    let sent = || {
        let runs = agent.runs().into_iter();
        let caddy = [
            action::CLUSTER_CADDY_CONFIGURE,
            action::ROUTE_CADDY_CONVERGE,
            action::ROUTE_CADDY_SWITCH,
        ];
        runs.filter(|run| caddy.contains(&run.kind.as_str()) || carries_zone(run))
            .count()
    };
    let rename = async || {
        let body = Some(json!({"domain": "renamed.prod"}));
        let path = format!("/api/v1/routes/{joining}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let create = async || {
        let body = Some(route_body("joining", "beside.prod"));
        router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await
    };
    let (orders, zone) = (sent(), zone_answer(&s).await);
    for op in [rename().await, create().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        let error = op["error"].as_str().unwrap();
        assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    }
    restart(&s).await;
    let mut settled = None;
    while settled.is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let recovery = "SELECT error_code FROM operations WHERE kind = 'route.caddy_converge'";
        let code = db::sql(recovery).unwrap().scalar::<Option<String>>().await;
        settled = code.unwrap().flatten();
    }
    assert_eq!(settled.as_deref(), Some("firewall.path_not_open"));
    // Neither Caddy got an order, no record changed, and DNS answers as before.
    assert_eq!((sent(), zone_answer(&s).await), (orders, zone));
    let route = db::routes::get(joining).await.unwrap().unwrap();
    assert_eq!(
        (route.domain.as_str(), route.status.as_str()),
        ("joining.prod", "active")
    );
    let refused = db::routes::by_domain("beside.prod").await.unwrap().unwrap();
    assert_eq!(refused.status, "failed");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(pending().await, ["router"]);

    admit(&s, rule).await;
    for op in [rename().await, create().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "existing.prod"), Value::Null);
    assert_eq!(upstream(&config, "joining.prod"), Value::Null);
    let zone = served_zone(&s);
    for name in ["renamed.prod", "beside.prod"] {
        assert_eq!(upstream(&config, name), "192.168.6.12:443");
        let admits = caddies.admits("joining", route_id(name).await).pop();
        let router = [WIREGUARD, LAN].map(str::to_owned).to_vec();
        assert_eq!(admits.unwrap(), Some(router), "{name}");
        let suffix = zone["suffixes"]["prod"].as_str();
        assert_eq!(zone["records"][name].as_str().or(suffix), Some(WIREGUARD));
    }
    assert!(pending().await.is_empty());
}

/// The LAN way that a kept proxy uses is denied, and the one without it is open: the next change recovers the Router by itself.
#[laravel::test(app = router_agent)]
async fn the_next_member_change_recovers_a_router_whose_new_way_is_open(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    deny(&s, LAN).await;
    private_route(&s, "joining", "beside.prod").await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "beside.prod"), "192.168.6.12:443");
}

/// A detached member comes back while the Router still has its proxy and could not do without it. The dial never changes.
#[laravel::test(app = router_agent)]
async fn a_member_rejoins_a_router_that_missed_its_detachment(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    deny(&s, WIREGUARD).await;
    let since = caddies.dials("router", id).len();
    let path = "/api/v1/clusters/1/nodes/existing";
    // The first try fails after the Router took the configuration. It keeps the proxy all the same.
    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_eq!(pending().await, ["router"]);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.node_add").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let dials = caddies.dials("router", id).split_off(since);
    assert!(!dials.is_empty());
    assert!(
        dials.iter().all(|dial| dial.as_deref() == Some(OVER_LAN)),
        "{dials:?}"
    );
    assert!(pending().await.is_empty());
    let member = caddies.admits("existing", route_id("existing.prod").await);
    let router = [WIREGUARD, LAN].map(str::to_owned).to_vec();
    assert_eq!(member.last().unwrap(), &Some(router));
}

/// A detach or a deactivation that a site of the Router would not survive: the detach is refused before anything changed, and the
/// deactivated Router keeps its proxies until the way without them is open.
#[laravel::test(app = router_agent)]
async fn a_site_of_the_router_outlives_a_detach_and_a_deactivation(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let id = front(&s, "router", "live.example.test").await;
    strict_member(&s).await;
    let rule = deny(&s, WIREGUARD).await;
    let agent = s.bus.agent().unwrap();
    let before = membership_steps(&s, 0).len();
    let op = detach_existing(&s).await;
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    assert_eq!(membership_steps(&s, 0).len(), before);
    let cluster = clusters::for_member("existing").await.unwrap();
    assert!(cluster.is_some() && pending().await.is_empty());

    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let error = op["result"]["withdrawn"]["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    assert_eq!(pending().await, ["router"]);
    // Nobody's firewall changes for it.
    assert!(clusters::departing_mail_holders().await.unwrap().is_empty());
    let converge = async || {
        let (body, path) = (json!({"node": "router"}), "/api/v1/routes/converge");
        router_operation(&s, Method::POST, path, Some(body), "route.caddy_converge").await
    };
    let op = converge().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(pending().await, ["router"]);
    // The Cluster can come back over the configuration that was kept.
    activate(&s).await;
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert!(pending().await.is_empty());

    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    admit(&s, rule).await;
    let before = agent.runs().len();
    let op = converge().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(
        configurations(&agent.runs().split_off(before), "router")[0]
            .1
            .is_null()
    );
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
    let dials = caddies.dials("router", id);
    let first = dials
        .iter()
        .position(|dial| dial.as_deref() == Some(BY_NAME));
    let created = dials.iter().position(Option::is_some).unwrap();
    assert!(
        dials[created..first.unwrap()]
            .iter()
            .all(|dial| dial.as_deref() == Some(OVER_LAN))
    );
}

/// A candidate serves a site by the private DNS. Its own proxy would dial the member over the LAN, which that denies: the
/// activation and the Router change are refused before the candidate gets anything.
#[laravel::test(app = router_agent)]
async fn a_router_candidate_keeps_the_dials_of_its_sites_on_refusal(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    db::set_role("joining", "ingress", "active", Utc::now())
        .await
        .unwrap();
    let id = front(&s, "joining", "live.example.test").await;
    assert_eq!(dialled(&caddies, "joining", id), BY_NAME);
    strict_member(&s).await;
    let rule = deny(&s, "192.168.6.12").await;
    let before = membership_steps(&s, 0).len();
    let set = async || {
        let path = "/api/v1/clusters/1/router/joining";
        router_operation(&s, Method::PUT, path, None, "cluster.router_set").await
    };
    let op = set().await;
    assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    assert_eq!(membership_steps(&s, 0).len(), before);
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    admit(&s, rule).await;
    let op = set().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    assert!(pending().await.is_empty());
}

/// Whom a private production site of a node that was a Router may ever admit.
fn assert_restricted(admits: &[Option<Vec<String>>]) {
    let created = admits.iter().position(Option::is_some).unwrap();
    for sources in admits[created..].iter().flatten() {
        assert!(!sources.is_empty(), "{admits:?}");
        let known = ["10.44.0.0/24", "10.44.0.12", "192.168.6.12"];
        let known = |source: &String| known.contains(&source.as_str());
        assert!(sources.iter().all(known), "{admits:?}");
    }
}

/// A replaced Router missed its withdrawal, and so did a deactivated one. Their private production sites stay restricted in every
/// configuration up to the one without the site, also when that is the last private site and its removal fails first.
#[laravel::test(app = router_agent)]
async fn a_former_routers_private_sites_stay_restricted_until_they_are_gone(app: Application) {
    use orbit_proto::action;

    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    private_route(&s, "router", "own.prod").await;
    let own = route_id("own.prod").await;
    let destroy = async |id: i64| {
        let path = format!("/api/v1/routes/{id}");
        let (status, reply) = call(&s, Method::DELETE, &path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        reply["data"]["id"].as_str().unwrap().to_owned()
    };

    // `joining` takes over, and the last order to `router` does not arrive.
    agent.hold_kind(action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/router/joining";
    let (status, reply) = call(&s, Method::PUT, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("router"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    assert_eq!(pending().await, ["router"]);
    // While it does not answer, its site cannot be removed: nothing is lost.
    let op = destroy(own).await;
    let done = crate::api::tests::finished(&s, &op).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(
        db::routes::get(own).await.unwrap().unwrap().status,
        "active"
    );
    refuses.set(None);

    // It becomes an owner before its last private site goes.
    let since = caddies.admits("router", own).len();
    let op = destroy(own).await;
    let done = crate::api::tests::finished(&s, &op).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let router = ["10.44.0.12", "192.168.6.12"].map(str::to_owned).to_vec();
    let admits = caddies.admits("router", own);
    assert_restricted(&admits);
    let changes = &admits[since..];
    assert_eq!(changes[0], Some(router));
    let gone = changes.iter().position(Option::is_none).unwrap();
    assert!(changes[gone..].iter().all(Option::is_none));
    assert!(last_config(&s, "router").is_null());
    assert!(pending().await.is_empty());

    // The same after a deactivation that `joining`, the Router now, missed: nothing takes the place of its rule.
    private_route(&s, "joining", "second.prod").await;
    let second = route_id("second.prod").await;
    let joining = route_id("joining.prod").await;
    let since = caddies.admits("joining", joining).len();
    refuses.set(Some("joining"));
    let op = router_operation(
        &s,
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        None,
        "cluster.deactivate",
    )
    .await;
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    refuses.set(None);
    assert_eq!(pending().await, ["joining"]);
    restart(&s).await;
    assert!(pending().await.is_empty());
    assert_eq!(last_config(&s, "joining")["proxies"], json!([]));
    // `joining.prod` is from before its node was the Router.
    for (id, since) in [(second, 0), (joining, since)] {
        assert_restricted(&caddies.admits("joining", id)[since..]);
        let op = destroy(id).await;
        let done = crate::api::tests::finished(&s, &op).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let admits = caddies.admits("joining", id).split_off(since);
        assert_restricted(&admits);
        assert_eq!(admits.last().unwrap(), &None);
    }
}

/// A Router that does not take the configuration after a Route change is on record, and gets it with the DNS answer after a restart.
#[laravel::test(app = router_agent)]
async fn a_router_that_missed_a_route_change_gets_it_after_a_restart(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let refuses = app.resolve::<Refuses>().await;
    refuses.set(Some("router"));
    let body = Some(route_body("joining", "missed.orbit"));
    let op = router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await;
    assert_eq!(op["status"], "failed", "{op}");
    assert_eq!(pending().await, ["router"]);
    refuses.set(None);
    restart(&s).await;
    assert!(pending().await.is_empty());
    let config = last_config(&s, "router");
    assert_eq!(upstream(&config, "missed.orbit"), "192.168.6.12:443");
    assert_eq!(served_zone(&s)["records"]["missed.orbit"], WIREGUARD);
}

/// Whom the site of `domain` on `node` admits now.
async fn admitted(caddies: &Caddies, node: &str, domain: &str) -> Vec<String> {
    let id = route_id(domain).await;
    caddies.admits(node, id).pop().unwrap().unwrap()
}

/// F1: the member is on the LAN alone. Without its proxy the Cluster suffix would answer its name with the Router itself, for the
/// Router's own site and for everyone else: no detach, and no recovery of a Router that kept the proxy.
#[laravel::test(app = router_agent)]
async fn a_lan_only_member_keeps_its_proxy_while_dns_leads_back_to_the_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let address = async |ip: Option<&str>| {
        let ip = ip.map(|ip| ip.parse().unwrap());
        db::vpn::set_wireguard_ip("existing", ip).await.unwrap();
    };
    let refused = async || {
        let steps = membership_steps(&s, 0).len();
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        let op = detach_existing(&s).await;
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        assert_eq!(membership_steps(&s, 0).len(), steps);
        assert!(clusters::for_member("existing").await.unwrap().is_some());
        assert_eq!(
            admitted(&caddies, "existing", "existing.prod").await,
            admits
        );
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        assert!(pending().await.is_empty());
    };
    address(None).await;
    // Its clients alone, then a site of the Router too.
    refused().await;
    let id = front(&s, "router", "live.example.test").await;
    refused().await;
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);

    // The address goes while the Router still has the proxy of the detached member.
    address(Some("10.44.0.11")).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    address(None).await;
    restart(&s).await;
    assert_eq!(pending().await, ["router"]);
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    let proxy = || caddies.proxy("router", "existing.prod");
    assert_eq!(proxy().as_deref(), Some(OVER_LAN));

    address(Some("10.44.0.11")).await;
    restart(&s).await;
    assert_eq!(zone.answer("existing.prod").as_deref(), Some("10.44.0.11"));
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert!(pending().await.is_empty());
}

/// Holds the `dns` holder's answer to `change`, and has the old Router refuse everything after it. Answers the ended Operation.
async fn withdrawal_refused(
    s: &TestState,
    refuses: &Refuses,
    (method, path, body): (Method, &str, Option<Value>),
) -> Value {
    let agent = s.bus.agent().unwrap();
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let (status, reply) = call(s, method, path, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("router"));
    s.bus.release_held();
    let op = crate::api::tests::finished(s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    assert_eq!(pending().await, ["router"]);
    op
}

/// F2: the replaced Router did not take its withdrawal, so its site still dials a third member over the LAN. That member admits it
/// in every configuration, until the site has its new way.
#[laravel::test(app = router_agent)]
async fn a_member_admits_a_replaced_router_until_its_site_dials_the_new_way(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    let since = caddies.admits("existing", existing).len();
    let path = "/api/v1/clusters/1/router/joining";
    withdrawal_refused(&s, &refuses, (Method::PUT, path, None)).await;
    let works = || {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = caddies.admits("existing", existing).split_off(since);
        assert!(!admits.is_empty());
        for sources in admits.iter().flatten() {
            for needed in [LAN, "192.168.6.12"] {
                assert!(sources.iter().any(|source| source == needed), "{admits:?}");
            }
        }
    };
    works();
    // It still refuses at the next start, and a change of the member's own Routes gives that its rule again.
    restart(&s).await;
    works();
    private_route(&s, "existing", "extra.prod").await;
    works();

    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    let router = ["10.44.0.12", "192.168.6.12"];
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        router
    );
    assert!(pending().await.is_empty());
}

/// F2 in direct mode: the members serve their names to WireGuard clients alone, and the former Router's site comes over the LAN.
#[laravel::test(app = router_agent)]
async fn a_direct_member_admits_the_former_router_until_its_site_dials_the_new_way(
    app: Application,
) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    without_tld().await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let path = "/api/v1/clusters/1/mode";
    let body = Some(json!({"mode": "direct"}));
    withdrawal_refused(&s, &refuses, (Method::PUT, path, body)).await;
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Direct);
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert!(admits.contains(&LAN.to_owned()), "{admits:?}");
        assert!(admits.contains(&"10.44.0.0/24".to_owned()), "{admits:?}");
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, ["10.44.0.0/24"]);
    assert!(pending().await.is_empty());
}

async fn without_tld() {
    let fields = clusters::Fields {
        name: "Production".into(),
        tld: None,
    };
    clusters::update(1, &fields, Utc::now()).await.unwrap();
}

/// F3: a deactivated Router on the internet's side serves a private production site. An activation that fails, or is cancelled, after
/// it was staged goes back to a configuration that still keeps strangers out, whichever node was to be the Router.
#[laravel::test(app = router_agent)]
async fn a_failed_activation_never_opens_the_private_site_of_an_ingress_node(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    private_route(&s, "router", "own.prod").await;
    let own = route_id("own.prod").await;
    let deactivate = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, deactivate, None, "cluster.deactivate").await;
    assert!(op["result"]["withdrawn"]["error"].is_null(), "{op}");
    assert!(pending().await.is_empty());
    let restricted = || {
        assert_restricted(&caddies.admits("router", own));
        assert!(caddies.site("router", own).last().unwrap().is_some());
    };
    restricted();

    let activate = "/api/v1/clusters/1/activate";
    let fails = async |router: &'static str, address: &'static str| {
        *listeners.lock().unwrap() = vec![(router, address, Listener::Closed)];
        let op = router_operation(&s, Method::POST, activate, None, "cluster.activate").await;
        assert_eq!(op["error_code"], "route.probe_failed", "{op}");
        listeners.lock().unwrap().clear();
        let cluster = clusters::get(1).await.unwrap().unwrap();
        assert_eq!(cluster.state, clusters::State::Inactive);
        restricted();
        restart(&s).await;
        restricted();
    };
    fails("router", "10.44.0.10:443").await;

    let agent = s.bus.agent().unwrap();
    agent.hold_kind(orbit_proto::action::CLUSTER_ROUTER_PROBE);
    let (status, reply) = call(&s, Method::POST, activate, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    let id = reply["data"]["id"].as_str().unwrap();
    assert!(s.operation_runs.request(id.parse().unwrap()));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, id).await;
    assert_eq!(op["status"], "cancelled", "{op}");
    restricted();
    restart(&s).await;
    restricted();

    let path = "/api/v1/clusters/1/router/joining";
    let op = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    fails("joining", "10.44.0.12:443").await;
}

/// F4: the member of a committed join does not take the rule that admits the Router alone. That stays on record through every
/// recovery, and holds nobody else up.
#[laravel::test(app = router_agent)]
async fn a_member_rule_stays_pending_until_the_member_confirms_it(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "joining", "joins.orbit").await;
    refuses.set(Some("joining"));
    let op = router_operation(&s, Method::PUT, JOINING_MEMBER, None, "cluster.node_add").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    assert!(clusters::for_member("joining").await.unwrap().is_some());
    for _ in 0..2 {
        restart(&s).await;
        assert!(!pending().await.is_empty());
        let admits = admitted(&caddies, "joining", "joins.orbit").await;
        assert_eq!(admits, [""; 0], "it kept the rule of the transition");
    }
    private_route(&s, "existing", "beside.prod").await;
    assert!(!pending().await.is_empty());

    refuses.set(None);
    restart(&s).await;
    let admits = admitted(&caddies, "joining", "joins.orbit").await;
    assert_eq!(admits, [WIREGUARD, LAN]);
    assert!(pending().await.is_empty());
    let before = s.bus.agent().unwrap().runs().len();
    restart(&s).await;
    assert_eq!(s.bus.agent().unwrap().runs().len(), before);
}

/// F5: the last private Route of a Cluster without a TLD gets a public name, and the Router misses that. The old name leaves the
/// zone before the Router loses its proxy.
#[laravel::test(app = router_agent)]
async fn a_recovered_router_takes_the_last_private_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    without_tld().await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "existing", "other.orbit").await;
    let destroy = format!("/api/v1/routes/{}", route_id("other.orbit").await);
    let op = router_operation(&s, Method::DELETE, &destroy, None, "route.destroy").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));

    refuses.set(Some("router"));
    let path = format!("/api/v1/routes/{}", route_id("existing.prod").await);
    let body = Some(json!({"domain": "shop.example.test", "publication": "public"}));
    let op = router_operation(&s, Method::PATCH, &path, body, "route.update").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let route = db::routes::by_domain("shop.example.test").await.unwrap();
    assert_eq!(route.unwrap().publication, "public");
    assert_eq!(pending().await, ["router"]);
    refuses.set(Some("dns"));
    restart(&s).await;
    let proxy = || caddies.proxy("router", "existing.prod");
    assert_eq!(proxy().as_deref(), Some(OVER_LAN));
    assert_eq!(pending().await, ["router"]);

    refuses.set(None);
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    restart(&s).await;
    assert_eq!(zone.answer("existing.prod"), None);
    let stored = db::vpn::cluster_answers().await.unwrap();
    assert!(
        stored.iter().all(|answer| answer.names.is_empty()),
        "{stored:?}"
    );
    let runs = agent.runs().split_off(before);
    let gone = runs.iter().position(|run| {
        carries_zone(run) && run.params["dns"]["records"]["existing.prod"].is_null()
    });
    let withdrawn = configurations(&runs, "router").remove(0);
    assert!(gone.unwrap() < withdrawn.0);
    assert_eq!(proxy(), None);
    assert_eq!(withdrawn.1["proxies"], json!([]));
    assert!(pending().await.is_empty());
}

/// F6: the `dns` holder refuses the zone of a detach, or applies it and its answer is lost. The membership comes back, and what it
/// owes stays on record: the Router's answer from the holder itself, then the member's rule for the Router alone.
#[laravel::test(app = router_agent)]
async fn a_failed_detach_owes_the_routers_answer_and_the_members_rule(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let agent = s.bus.agent().unwrap();
    let faults = [("dns", WIREGUARD), ("dns lost", "10.44.0.11")];
    for (turn, (fault, served)) in faults.into_iter().chain(faults).enumerate() {
        // First the hub's own order carries the zone, then the holder has one for it.
        if turn == faults.len() {
            let known = orbit_proto::state::KnownRoles {
                known_roles: Some(orbit_proto::ROLES.iter().map(|&r| r.to_owned()).collect()),
                capabilities: vec![orbit_proto::DNS_CONVERGE_CAPABILITY.into()],
                ..Default::default()
            };
            s.node_states.record_known_roles("vpn", known);
        }
        refuses.set(Some(fault));
        let op = detach_existing(&s).await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert!(clusters::for_member("existing").await.unwrap().is_some());
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(served));
        // Both ways in, for whichever answer is out there.
        let open = async || {
            let admits = admitted(&caddies, "existing", "existing.prod").await;
            assert_eq!(admits, [""; 0], "{fault}");
            let proxy = caddies.proxy("router", "existing.prod");
            assert_eq!(proxy.as_deref(), Some(OVER_LAN));
            assert_eq!(pending().await, ["router", "rule:existing"], "{fault}");
        };
        open().await;
        refuses.set(Some("dns"));
        restart(&s).await;
        open().await;

        refuses.set(None);
        let before = agent.runs().len();
        restart(&s).await;
        let runs = agent.runs().split_off(before);
        let confirmed = runs.iter().position(carries_zone).expect(fault);
        let own = runs[confirmed].kind == orbit_proto::action::DNS_CONVERGE;
        assert_eq!(own, turn >= faults.len());
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        assert!(confirmed < configurations(&runs, "existing").remove(0).0);
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN], "{fault}");
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        assert!(pending().await.is_empty());
        let before = agent.runs().len();
        restart(&s).await;
        assert_eq!(agent.runs().len(), before, "{fault}");
    }
}

/// The holder applied the zone of a Router or mode change, its answer was lost, and it does not confirm the prior zone either. Clients
/// can be led to both sides, so the rollback takes nothing away: that waits for a recovery the holder confirmed.
#[laravel::test(app = router_agent)]
async fn a_rolled_back_cutover_keeps_both_ways_until_dns_is_confirmed(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    without_tld().await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "existing", "extra.orbit").await;
    let answer = || zone.answer("existing.prod").unwrap();
    let admits = async || admitted(&caddies, "existing", "existing.prod").await;
    let proxy = |router: &str| caddies.proxy(router, "existing.prod");
    let change = async |path: &str, body: Option<Value>, kind: &str| {
        let op = router_operation(&s, Method::PUT, path, body, kind).await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert!(!pending().await.is_empty());
    };
    let recovered = async || {
        refuses.set(Some("dns"));
        restart(&s).await;
        assert!(!pending().await.is_empty());
        refuses.set(None);
        restart(&s).await;
        assert!(pending().await.is_empty());
        let before = s.bus.agent().unwrap().runs().len();
        restart(&s).await;
        assert_eq!(s.bus.agent().unwrap().runs().len(), before);
    };
    let mode = "/api/v1/clusters/1/mode";
    let direct = || Some(json!({"mode": "direct"}));

    refuses.set(Some("dns lost once"));
    let path = "/api/v1/clusters/1/router/joining";
    change(path, None, "cluster.router_set").await;
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.active_router(), Some("router"));
    assert_eq!(answer(), "10.44.0.12");
    for router in ["router", "joining"] {
        assert_eq!(proxy(router).as_deref(), Some(OVER_LAN), "{router}");
    }
    let both = [WIREGUARD, "10.44.0.12", LAN, "192.168.6.12"];
    assert_eq!(admits().await, both);
    recovered().await;
    assert_eq!(answer(), WIREGUARD);
    assert_eq!(
        (proxy("router").as_deref(), proxy("joining")),
        (Some(OVER_LAN), None)
    );
    assert_eq!(admits().await, [WIREGUARD, LAN]);

    refuses.set(Some("dns lost once"));
    change(mode, direct(), "cluster.mode_set").await;
    assert_eq!(answer(), "10.44.0.11");
    assert_eq!(admits().await, [WIREGUARD, LAN, "10.44.0.0/24"]);
    assert_eq!(proxy("router").as_deref(), Some(OVER_LAN));
    recovered().await;
    assert_eq!(answer(), WIREGUARD);
    assert_eq!(admits().await, [WIREGUARD, LAN]);

    let op = router_operation(&s, Method::PUT, mode, direct(), "cluster.mode_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    refuses.set(Some("dns lost once"));
    let body = Some(json!({"mode": "router", "router": "router"}));
    change(mode, body, "cluster.mode_set").await;
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Direct);
    assert_eq!(answer(), WIREGUARD);
    assert_eq!(proxy("router").as_deref(), Some(OVER_LAN));
    assert_eq!(admits().await, [WIREGUARD, LAN, "10.44.0.0/24"]);
    recovered().await;
    assert_eq!(answer(), "10.44.0.11");
    assert_eq!(admits().await, ["10.44.0.0/24"]);
    assert_eq!(proxy("router"), None);
}

const NETWORK: &str = "10.44.0.0/24";

/// Nothing is owed, and a new Hub finds nothing to do.
async fn assert_idle(s: &TestState) {
    assert!(pending().await.is_empty(), "{:?}", pending().await);
    let before = s.bus.agent().unwrap().runs().len();
    restart(s).await;
    assert_eq!(s.bus.agent().unwrap().runs().len(), before);
}

async fn join(s: &TestState, node: &str) -> Value {
    let path = format!("/api/v1/clusters/1/nodes/{node}");
    router_operation(s, Method::PUT, &path, None, "cluster.node_add").await
}

/// F4: another node joins before anything recovered the refused rule of a committed join. That change settles what the Router owes
/// and must not take the member's rule for confirmed.
#[laravel::test(app = router_agent)]
async fn a_later_join_leaves_a_refused_member_rule_owed(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "joining", "joins.orbit").await;
    refuses.set(Some("joining"));
    let op = join(&s, "joining").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let op = join(&s, "fresh").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let owed = async || {
        assert_eq!(pending().await, ["rule:joining"]);
        let admits = admitted(&caddies, "joining", "joins.orbit").await;
        assert_eq!(admits, [""; 0]);
    };
    owed().await;
    restart(&s).await;
    owed().await;
    refuses.set(None);
    restart(&s).await;
    let admits = admitted(&caddies, "joining", "joins.orbit").await;
    assert_eq!(admits, [WIREGUARD, LAN]);
    assert_idle(&s).await;
}

/// F6: another node joins before anything recovered a detach that the `dns` holder did not confirm. While it still refuses, the
/// join is refused too. Then the holder confirms the Router's answer, and only after that the member admits the Router alone.
#[laravel::test(app = router_agent)]
async fn a_later_join_settles_a_failed_detach_first(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    for (fault, served) in [("dns", WIREGUARD), ("dns lost", "10.44.0.11")] {
        refuses.set(Some(fault));
        let op = detach_existing(&s).await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(served));
        refuses.set(Some("dns"));
        let op = join(&s, "fresh").await;
        assert_eq!(op["error_code"], "test.refused", "{op}");
        assert!(clusters::for_member("fresh").await.unwrap().is_none());
        assert_eq!(pending().await, ["router", "rule:existing"], "{fault}");
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [""; 0], "{fault}");
        let proxy = || caddies.proxy("router", "existing.prod");
        assert_eq!(proxy().as_deref(), Some(OVER_LAN));

        refuses.set(None);
        let before = agent.runs().len();
        let op = join(&s, "fresh").await;
        assert_eq!(op["status"], "succeeded", "{op}");
        let runs = agent.runs().split_off(before);
        let confirmed = runs.iter().position(carries_zone).expect(fault);
        assert!(confirmed < configurations(&runs, "existing").remove(0).0);
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN], "{fault}");
        assert_eq!(proxy().as_deref(), Some(OVER_LAN));
        assert_idle(&s).await;
        let body = Some(json!({"force": true}));
        let op = router_operation(
            &s,
            Method::DELETE,
            FRESH_MEMBER,
            body,
            "cluster.node_remove",
        )
        .await;
        assert_eq!(op["status"], "succeeded", "{op}");
    }
}

/// F8: an ordinary member owes its rule and has a site that proxies to another owner's name. It never was a Router, so that owner
/// neither admits it nor believes its headers.
#[laravel::test(app = router_agent)]
async fn a_member_that_owes_its_rule_is_no_router_to_the_others(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    live_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(&s, "joining", "joins.orbit").await;
    front(&s, "joining", "live.example.test").await;
    refuses.set(Some("joining"));
    let op = join(&s, "joining").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    restart(&s).await;
    assert_eq!(pending().await, ["rule:joining"]);
    for name in ["extra.prod", "more.prod"] {
        private_route(&s, "existing", name).await;
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [WIREGUARD, LAN]);
        assert_eq!(caddies.trusted("existing"), [WIREGUARD, LAN]);
        restart(&s).await;
        assert_eq!(pending().await, ["rule:joining"]);
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(caddies.trusted("existing"), [WIREGUARD, LAN]);
    assert_idle(&s).await;
}

/// F3: the node that was the Router is an ordinary app node, without `ingress` or a public Route. Another node is to be the Router,
/// and that fails or is cancelled: the private production site stays as closed as the deactivation left it.
#[laravel::test(app = router_agent)]
async fn a_failed_activation_of_another_router_keeps_the_former_ones_site_closed(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let set = async |router: &str| {
        let path = format!("/api/v1/clusters/1/router/{router}");
        let op = router_operation(&s, Method::PUT, &path, None, "cluster.router_set").await;
        assert_eq!(op["status"], "succeeded", "{op}");
    };
    set("joining").await;
    private_route(&s, "joining", "own.prod").await;
    let own = route_id("own.prod").await;
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert!(op["result"]["withdrawn"]["error"].is_null(), "{op}");
    assert_eq!(admitted(&caddies, "joining", "own.prod").await, [NETWORK]);
    set("router").await;
    let since = caddies.admits("joining", own).len();
    let restricted = async || {
        let admits = caddies.admits("joining", own).split_off(since);
        assert!(!admits.is_empty(), "the activation was staged");
        for sources in &admits {
            let sources = sources.as_ref().unwrap();
            assert!(!sources.is_empty(), "{admits:?}");
            let known = [NETWORK, WIREGUARD, LAN];
            assert!(sources.iter().all(|at| known.contains(&at.as_str())));
        }
        assert_eq!(admits.last().unwrap().as_ref().unwrap(), &[NETWORK]);
    };

    let activate = "/api/v1/clusters/1/activate";
    *listeners.lock().unwrap() = vec![("router", "10.44.0.10:443", Listener::Closed)];
    let op = router_operation(&s, Method::POST, activate, None, "cluster.activate").await;
    listeners.lock().unwrap().clear();
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    restricted().await;
    restart(&s).await;
    restricted().await;

    let agent = s.bus.agent().unwrap();
    agent.hold_kind(orbit_proto::action::CLUSTER_ROUTER_PROBE);
    let (status, reply) = call(&s, Method::POST, activate, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    let id = reply["data"]["id"].as_str().unwrap();
    assert!(s.operation_runs.request(id.parse().unwrap()));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, id).await;
    assert_eq!(op["status"], "cancelled", "{op}");
    restricted().await;
    assert_idle(&s).await;
    restricted().await;
}

/// A Cluster without a TLD whose last private Route got a public name, which the Router missed.
async fn last_name_gone(app: &Application, s: &TestState) {
    live_cluster(s).await;
    without_tld().await;
    let refuses = app.resolve::<Refuses>().await;
    private_route(s, "existing", "other.orbit").await;
    let destroy = format!("/api/v1/routes/{}", route_id("other.orbit").await);
    let op = router_operation(s, Method::DELETE, &destroy, None, "route.destroy").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    refuses.set(Some("router"));
    let path = format!("/api/v1/routes/{}", route_id("existing.prod").await);
    let body = Some(json!({"domain": "shop.example.test", "publication": "public"}));
    let op = router_operation(s, Method::PATCH, &path, body, "route.update").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
}

/// F5: the next change comes before any recovery: a deactivation, or a join. The old name leaves the zone, confirmed and expired,
/// before the Router loses its proxy.
async fn takes_the_name_out(
    app: &Application,
    s: &TestState,
    (method, path, kind): (Method, &str, &str),
) {
    let zone = app.resolve::<HeldZone>().await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    last_name_gone(app, s).await;
    let proxy = || caddies.proxy("router", "existing.prod");
    refuses.set(Some("dns"));
    let op = router_operation(s, method.clone(), path, None, kind).await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
    assert_eq!(proxy().as_deref(), Some(OVER_LAN));

    refuses.set(None);
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let op = router_operation(s, method, path, None, kind).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(zone.answer("existing.prod"), None);
    let stored = db::vpn::cluster_answers().await.unwrap();
    assert!(
        stored.iter().all(|answer| answer.names.is_empty()),
        "{stored:?}"
    );
    let runs = agent.runs().split_off(before);
    let gone = runs.iter().position(|run| {
        carries_zone(run) && run.params["dns"]["records"]["existing.prod"].is_null()
    });
    assert!(gone.unwrap() < configurations(&runs, "router").remove(0).0);
    assert_eq!(proxy(), None);
    assert_idle(s).await;
}

#[laravel::test(app = router_agent)]
async fn a_deactivation_takes_a_missed_last_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let change = (
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        "cluster.deactivate",
    );
    takes_the_name_out(&app, &s, change).await;
}

#[laravel::test(app = router_agent)]
async fn a_later_join_takes_a_missed_last_name_out_of_dns(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    let change = (Method::PUT, FRESH_MEMBER, "cluster.node_add");
    takes_the_name_out(&app, &s, change).await;
}

async fn make_ingress(node: &str) {
    db::set_role(node, "ingress", "active", Utc::now())
        .await
        .unwrap();
}

/// F7: the owner behind the Router's site is an ingress node. A deactivation keeps strangers away from its private site, and lets
/// the Router in over the LAN for as long as that one keeps the proxy.
#[laravel::test(app = router_agent)]
async fn a_deactivated_routers_site_reaches_an_ingress_owner_until_it_let_go(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    let since = caddies.admits("existing", existing).len();
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = caddies.admits("existing", existing).split_off(since);
        assert!(!admits.is_empty());
        for sources in admits.iter().flatten() {
            assert!(sources.contains(&LAN.to_owned()), "{admits:?}");
            let known = [NETWORK, WIREGUARD, LAN];
            assert!(
                sources.iter().all(|at| known.contains(&at.as_str())),
                "{admits:?}"
            );
        }
        // The Router has its proxies to drop, and the owner the exception for it.
        assert_eq!(pending().await, ["router", "rule:existing"]);
        restart(&s).await;
    }
    refuses.set(None);
    let before = s.bus.agent().unwrap().runs().len();
    restart(&s).await;
    let runs = s.bus.agent().unwrap().runs().split_off(before);
    assert!(configurations(&runs, "router")[0].0 < configurations(&runs, "existing")[0].0);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// F9: an ingress member leaves. It admits the Router over the LAN while that one has the proxy, and WireGuard alone afterwards. If
/// it misses that last step it is asked again, and no Router gets in through the firewall for it.
#[laravel::test(app = router_agent)]
async fn a_detached_ingress_member_ends_with_wireguard_alone(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    let rules = configurations(&runs, "existing");
    let withdrawn = configurations(&runs, "router").remove(0).0;
    let [(opened, both), (closed, alone)] = &rules[..] else {
        panic!("{rules:?}");
    };
    assert!(*opened < withdrawn && withdrawn < *closed);
    assert!(sources(both).contains(&LAN) && sources(both).contains(&NETWORK));
    assert_eq!(sources(alone), [NETWORK]);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;

    let op = join(&s, "existing").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("existing"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), BY_NAME);
        assert_eq!(pending().await, ["rule:existing"]);
        assert!(clusters::departing_mail_holders().await.unwrap().is_empty());
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert!(admits.contains(&LAN.to_owned()), "{admits:?}");
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;

    // It is the Router that misses the end: its site still comes over the LAN, and so may it.
    let op = join(&s, "existing").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    detached_behind_the_router(&s, &refuses, &["existing"]).await;
    refuses.set(Some("router"));
    for _ in 0..2 {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK, WIREGUARD, LAN]);
        assert_eq!(pending().await, ["router", "rule:existing"]);
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// The deactivated Router keeps its proxies for its site, and the activation of another one fails. The owner lets the kept dial in all
/// along and nobody else from outside, and closes that way too once the old Router let go.
#[laravel::test(app = router_agent)]
async fn a_failed_activation_keeps_the_way_of_a_former_routers_site(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let listeners = app.resolve::<Listeners>().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert!(op["result"]["withdrawn"]["error"].is_string(), "{op}");
    let path = "/api/v1/clusters/1/router/joining";
    let op = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let since = caddies.admits("existing", existing).len();
    *listeners.lock().unwrap() = vec![("joining", "10.44.0.12:443", Listener::Closed)];
    let path = "/api/v1/clusters/1/activate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.activate").await;
    listeners.lock().unwrap().clear();
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    let admits = caddies.admits("existing", existing).split_off(since);
    assert!(!admits.is_empty());
    for sources in admits.iter().flatten() {
        assert!(sources.contains(&LAN.to_owned()), "{admits:?}");
        assert!(sources.contains(&NETWORK.to_owned()), "{admits:?}");
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// What makes a node one that strangers visit.
#[derive(Clone, Copy, Debug)]
enum Facing {
    Ingress,
    PublicRoute,
}

impl Facing {
    async fn make(self, s: &TestState, node: &str) {
        match self {
            Self::Ingress => make_ingress(node).await,
            Self::PublicRoute => {
                let upstream = "http://203.0.113.20:8080";
                public_site(s, node, "shop.example.test", upstream).await;
            }
        }
    }

    /// Takes that away again, as ordinary maintenance does. No Cluster rule of the node changes with it.
    async fn end(self, s: &TestState, node: &str) {
        match self {
            Self::Ingress => db::sql(
                "DELETE FROM node_roles WHERE role = 'ingress' AND node = (SELECT id FROM nodes WHERE name = ?1)",
            )
            .unwrap()
            .bind(node)
            .statement()
            .await
            .map(|_| ())
            .unwrap(),
            Self::PublicRoute => {
                let path = format!("/api/v1/routes/{}", route_id("shop.example.test").await);
                let op = router_operation(s, Method::DELETE, &path, None, "route.destroy").await;
                assert_eq!(op["status"], "succeeded", "{op}");
            }
        }
    }
}

/// F7: the Router of the deactivated Cluster cannot let go of its proxies, because the way without them is denied. The owner that
/// strangers visit admits the dial that is in use through every retry, and nobody else from outside.
async fn deactivated_with_a_denied_way(app: &Application, facing: Facing) {
    let s = state(app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    facing.make(&s, "existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    strict_member(&s).await;
    let rule = deny(&s, WIREGUARD).await;
    let since = caddies.admits("existing", existing).len();
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let error = op["result"]["withdrawn"]["error"].as_str().unwrap();
    assert!(error.contains("denies 443/tcp to 10.44.0.10"), "{error}");
    let converge = async |node: &str| {
        let (body, path) = (json!({"node": node}), "/api/v1/routes/converge");
        let op = router_operation(&s, Method::POST, path, Some(body), "route.caddy_converge").await;
        assert_eq!(op["status"], "succeeded", "{op}");
    };
    for node in ["router", "existing"] {
        assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
        let admits = caddies.admits("existing", existing).split_off(since);
        assert!(!admits.is_empty());
        for sources in admits.iter().flatten() {
            assert_eq!(sources, &[NETWORK, WIREGUARD, LAN], "{facing:?} {admits:?}");
        }
        assert_eq!(pending().await, ["router", "rule:existing"], "{facing:?}");
        converge(node).await;
    }
    admit(&s, rule).await;
    let agent = s.bus.agent().unwrap();
    let before = agent.runs().len();
    converge("router").await;
    let runs = agent.runs().split_off(before);
    assert!(configurations(&runs, "router")[0].0 < configurations(&runs, "existing")[0].0);
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

#[laravel::test(app = router_agent)]
async fn a_denied_way_keeps_an_ingress_owner_open_to_the_deactivated_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    deactivated_with_a_denied_way(&app, Facing::Ingress).await;
}

#[laravel::test(app = router_agent)]
async fn a_denied_way_keeps_a_public_owner_open_to_the_deactivated_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    deactivated_with_a_denied_way(&app, Facing::PublicRoute).await;
}

/// F7: the Router is offline. The deactivation finishes without it, and the ingress owner still knows the way it comes back by.
#[laravel::test(app = router_agent)]
async fn an_offline_router_is_deactivated_and_finds_its_way_back(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    make_ingress("existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let seen = async |at| {
        crate::presence::test_seen("router", "0.1.0", at)
            .await
            .unwrap();
    };
    seen(Utc::now() - chrono::TimeDelta::minutes(1)).await;
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.state, clusters::State::Inactive);
    assert_eq!(cluster.router_status.as_deref(), Some("active"));
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, [NETWORK, WIREGUARD, LAN]);
    seen(Utc::now()).await;
    refuses.set(None);
    restart(&s).await;
    assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    assert_eq!(
        admitted(&caddies, "existing", "existing.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
}

/// F10: an owner that a detach closed joins again. It lets the Router in over the LAN before that dials it there, and keeps the
/// clients of the earlier answer until that expired. Every failure on the way leaves a way that works, and a record of the rest.
async fn rejoined_after_it_was_closed(app: &Application, facing: Facing) {
    let s = state(app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let zone = app.resolve::<HeldZone>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    facing.make(&s, "existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let admits = async || admitted(&caddies, "existing", "existing.prod").await;
    let dial = || dialled(&caddies, "router", id);
    let both = [NETWORK, WIREGUARD, LAN];
    let closed = async || {
        assert_eq!(
            (dial().as_str(), admits().await),
            (BY_NAME, vec![NETWORK.to_owned()])
        );
        assert!(clusters::for_member("existing").await.unwrap().is_none());
    };
    closed().await;
    assert_idle(&s).await;

    // The owner refuses to let the Router in: that one never gets the dial.
    refuses.set(Some("existing"));
    let before = agent.runs().len();
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let runs = agent.runs().split_off(before);
    let dialling = configurations(&runs, "router").into_iter();
    assert!(
        dialling
            .map(|(_, config)| upstream(&config, "existing.prod"))
            .all(|at| at.is_null())
    );
    closed().await;
    refuses.set(None);
    restart(&s).await;
    closed().await;
    assert_idle(&s).await;

    // The Router refuses its configuration, or cannot reach the owner after it took that.
    refuses.set(Some("router"));
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    assert_eq!(
        (dial().as_str(), admits().await),
        (BY_NAME, both.map(str::to_owned).to_vec())
    );
    assert_eq!(pending().await, ["router", "rule:existing"]);
    refuses.set(None);
    restart(&s).await;
    closed().await;
    assert_idle(&s).await;
    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    closed().await;
    assert_idle(&s).await;

    // The holder has the Router's answer, and its receipt is on the way.
    let before = agent.runs().len();
    let rejoin = async || {
        agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
        let path = "/api/v1/clusters/1/nodes/existing";
        let (status, reply) = call(&s, Method::PUT, path, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        agent.wait_for_held_receipt().await;
        assert_eq!(zone.answer("existing.prod").as_deref(), Some(WIREGUARD));
        assert_eq!(
            (dial().as_str(), admits().await),
            (OVER_LAN, both.map(str::to_owned).to_vec())
        );
        reply["data"]["id"].as_str().unwrap().to_owned()
    };
    let op = rejoin().await;
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, &op).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    let rules = configurations(&runs, "existing");
    let [(opened, _), (narrowed, _)] = &rules[..] else {
        panic!("{rules:?}");
    };
    let dialling = configurations(&runs, "router").remove(0).0;
    let answered = runs.iter().position(carries_zone).unwrap();
    assert!(*opened < dialling && dialling < answered && answered < *narrowed);
    assert_eq!(
        (dial().as_str(), admits().await),
        (OVER_LAN, vec![WIREGUARD.into(), LAN.into()])
    );
    assert_idle(&s).await;

    // It misses the last rule: both ways stay until a recovery narrows them.
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let op = rejoin().await;
    refuses.set(Some("existing"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, &op).await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    for _ in 0..2 {
        assert_eq!(
            (dial().as_str(), admits().await),
            (OVER_LAN, both.map(str::to_owned).to_vec())
        );
        assert!(pending().await.contains(&"rule:existing".to_owned()));
        restart(&s).await;
    }
    refuses.set(None);
    restart(&s).await;
    assert_eq!(
        (dial().as_str(), admits().await),
        (OVER_LAN, vec![WIREGUARD.into(), LAN.into()])
    );
    assert_idle(&s).await;
}

#[laravel::test(app = router_agent)]
async fn a_rejoining_ingress_owner_admits_the_router_before_it_dials(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    rejoined_after_it_was_closed(&app, Facing::Ingress).await;
}

#[laravel::test(app = router_agent)]
async fn a_rejoining_public_owner_admits_the_router_before_it_dials(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    rejoined_after_it_was_closed(&app, Facing::PublicRoute).await;
}

/// F10 for an ordinary app node: its own time as the Router closed it. It joins the Cluster of another Router the same way, and a
/// join that fails leaves it as closed as it was.
#[laravel::test(app = router_agent)]
async fn a_former_router_admits_the_next_one_before_it_dials(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let agent = s.bus.agent().unwrap();
    let run = async |method: Method, path: &str, kind: &str| {
        let op = router_operation(&s, method, path, None, kind).await;
        assert_eq!(op["status"], "succeeded", "{op}");
    };
    let set = "/api/v1/clusters/1/router";
    run(Method::PUT, &format!("{set}/joining"), "cluster.router_set").await;
    private_route(&s, "joining", "own.prod").await;
    run(
        Method::POST,
        "/api/v1/clusters/1/deactivate",
        "cluster.deactivate",
    )
    .await;
    run(Method::PUT, &format!("{set}/router"), "cluster.router_set").await;
    let force = Some(json!({"force": true}));
    let (status, reply) = call(&s, Method::DELETE, JOINING_MEMBER, force).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    run(
        Method::POST,
        "/api/v1/clusters/1/activate",
        "cluster.activate",
    )
    .await;
    let id = public_site(&s, "router", "live.example.test", "https://own.prod").await;
    let admits = async || admitted(&caddies, "joining", "own.prod").await;
    assert_eq!(dialled(&caddies, "router", id), "own.prod:443");
    assert_eq!(admits().await, [NETWORK]);

    *REFUSE_UPSTREAM.lock().unwrap() = Some("192.168.6.12:443");
    let op = join(&s, "joining").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_eq!(dialled(&caddies, "router", id), "own.prod:443");
    assert_eq!(admits().await, [NETWORK]);
    assert_idle(&s).await;

    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let (status, reply) = call(&s, Method::PUT, JOINING_MEMBER, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(dialled(&caddies, "router", id), "192.168.6.12:443");
    assert_eq!(admits().await, [NETWORK, WIREGUARD, LAN]);
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(admits().await, [WIREGUARD, LAN]);
    assert_idle(&s).await;
}

/// The same order when a Cluster goes from direct to Router mode, whatever the names of the nodes: each owner lets the Router in
/// before that gets its proxies, and it gets none while one refuses.
#[laravel::test(app = router_agent)]
async fn a_mode_change_opens_the_owners_before_the_router_dials(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    without_tld().await;
    private_route(&s, "joining", "extra.orbit").await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let mode = "/api/v1/clusters/1/mode";
    let direct = Some(json!({"mode": "direct"}));
    let op = router_operation(&s, Method::PUT, mode, direct, "cluster.mode_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let id = public_site(&s, "existing", "live.example.test", "https://joining.prod").await;
    let to_router = async || {
        let body = Some(json!({"mode": "router", "router": "existing"}));
        router_operation(&s, Method::PUT, mode, body, "cluster.mode_set").await
    };
    let agent = s.bus.agent().unwrap();
    refuses.set(Some("joining"));
    let before = agent.runs().len();
    let op = to_router().await;
    assert_eq!(op["error_code"], "test.refused", "{op}");
    let runs = agent.runs().split_off(before);
    let given = configurations(&runs, "existing").into_iter();
    assert!(
        given
            .map(|(_, config)| config["proxies"].clone())
            .all(|proxies| proxies == json!([]))
    );
    assert_eq!(dialled(&caddies, "existing", id), "joining.prod:443");
    // The rollback is over all the same. The owner owes its rule, for the next request or a restart.
    let cluster = clusters::get(1).await.unwrap().unwrap();
    assert_eq!(cluster.mode, clusters::Mode::Direct);
    assert_eq!((cluster.router, cluster.router_status), (None, None));
    assert_eq!(pending().await, ["rule:joining"]);
    refuses.set(None);

    // The change fails after the Router dials the owner: that lets go of it only after the Router did.
    *REFUSE_UPSTREAM.lock().unwrap() = Some("192.168.6.12:443");
    let before = agent.runs().len();
    let op = to_router().await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    let runs = agent.runs().split_off(before);
    let [router, owner] = ["existing", "joining"].map(|node| configurations(&runs, node));
    assert_eq!((router.len(), owner.len()), (2, 2), "{runs:?}");
    assert!(owner[0].0 < router[0].0 && router[1].0 < owner[1].0);
    assert_eq!(dialled(&caddies, "existing", id), "joining.prod:443");
    assert_eq!(
        admitted(&caddies, "joining", "joining.prod").await,
        [NETWORK]
    );
    assert_idle(&s).await;
    let before = agent.runs().len();
    let op = to_router().await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let runs = agent.runs().split_off(before);
    assert!(configurations(&runs, "joining")[0].0 < configurations(&runs, "existing")[0].0);
    assert_eq!(dialled(&caddies, "existing", id), "192.168.6.12:443");
    assert_idle(&s).await;
}

/// The candidate of a Router change fails its probe and then keeps its proxies, too. The member that its site dials by them goes on
/// admitting it beside the Router until the same request got further.
#[laravel::test(app = router_agent)]
async fn a_candidate_that_keeps_its_proxies_stays_admitted(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    let id = front(&s, "joining", "live.example.test").await;
    let path = "/api/v1/clusters/1/router/joining";
    agent.hold_kind(orbit_proto::action::CLUSTER_ROUTER_PROBE);
    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let (status, reply) = call(&s, Method::PUT, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("joining"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    let both = [WIREGUARD, "10.44.0.12", LAN, "192.168.6.12"];
    assert_eq!(admitted(&caddies, "existing", "existing.prod").await, both);
    refuses.set(None);
    let op = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "joining", id), OVER_LAN);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, ["10.44.0.12", "192.168.6.12"]);
    assert_idle(&s).await;
}

/// F12: a detach closed the owner because strangers visit its node. They do not any more, but its private site is as it was left. A
/// join that fails, wherever it does, goes back to exactly that.
async fn closed_through_failed_joins(app: &Application, facing: Facing) {
    let s = state(app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    facing.make(&s, "existing").await;
    let id = front(&s, "router", "live.example.test").await;
    let existing = route_id("existing.prod").await;
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let since = caddies.admits("existing", existing).len();
    let both = [NETWORK, WIREGUARD, LAN];
    let closed = async || {
        let admits = caddies.admits("existing", existing);
        assert_eq!(
            admits.last().unwrap().as_ref().unwrap(),
            &[NETWORK],
            "{facing:?}"
        );
        for sources in &admits[since - 1..] {
            let sources = sources.as_ref().unwrap();
            assert!(!sources.is_empty(), "{facing:?} {admits:?}");
            assert!(
                sources.iter().all(|at| both.contains(&at.as_str())),
                "{admits:?}"
            );
        }
        assert_eq!(dialled(&caddies, "router", id), BY_NAME);
        assert!(clusters::for_member("existing").await.unwrap().is_none());
    };
    closed().await;
    facing.end(&s, "existing").await;
    closed().await;

    for fault in ["probe", "owner", "router"] {
        let code = match fault {
            "probe" => {
                *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
                "route.probe_failed"
            }
            "owner" => {
                refuses.set(Some("existing"));
                "test.refused"
            }
            _ => {
                refuses.set(Some("router"));
                "test.refused"
            }
        };
        let op = join(&s, "existing").await;
        assert_eq!(op["error_code"], code, "{fault}: {op}");
        refuses.set(None);
        restart(&s).await;
        closed().await;
        assert_idle(&s).await;
        closed().await;
    }

    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::PUT, path, None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    assert_eq!(admitted(&caddies, "existing", "existing.prod").await, both);
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(dialled(&caddies, "router", id), OVER_LAN);
    let admits = admitted(&caddies, "existing", "existing.prod").await;
    assert_eq!(admits, [WIREGUARD, LAN]);
    assert_idle(&s).await;
}

#[laravel::test(app = router_agent)]
async fn a_failed_join_keeps_an_owner_closed_after_its_public_route_went(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    closed_through_failed_joins(&app, Facing::PublicRoute).await;
}

#[laravel::test(app = router_agent)]
async fn a_failed_join_keeps_an_owner_closed_after_its_ingress_role_went(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    closed_through_failed_joins(&app, Facing::Ingress).await;
}

/// The same facts can go before the owner took the last rule of its detach.
#[laravel::test(app = router_agent)]
async fn a_missed_last_rule_still_closes_an_owner_whose_public_route_went(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    for facing in [Facing::PublicRoute, Facing::Ingress] {
        let s = state(&app).await;
        if clusters::get(1).await.unwrap().is_none() {
            two_owner_cluster(&s).await;
            front(&s, "router", "live.example.test").await;
        } else {
            let op = join(&s, "existing").await;
            assert_eq!(op["status"], "succeeded", "{op}");
        }
        let caddies = app.resolve::<Caddies>().await;
        let refuses = app.resolve::<Refuses>().await;
        facing.make(&s, "existing").await;
        // The Router misses the end, and so the owner waits for it.
        detached_behind_the_router(&s, &refuses, &["existing"]).await;
        facing.end(&s, "existing").await;
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK, WIREGUARD, LAN]);
        restart(&s).await;
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK], "{facing:?}");
        assert_idle(&s).await;
    }
}

/// The other way round: nobody ever closed this owner. While it joins it is as restricted as any, and a join that fails gives direct
/// visitors their way in back.
#[laravel::test(app = router_agent)]
async fn a_failed_join_opens_an_owner_again_that_was_open(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let open = async || {
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [""; 0]);
    };
    open().await;
    for _ in 0..2 {
        *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
        let op = join(&s, "existing").await;
        assert_eq!(op["error_code"], "route.probe_failed", "{op}");
        open().await;
        assert_idle(&s).await;
        open().await;
    }
}

/// The holder of the fleet Mailpit serves both ways while it leaves, by a rule of another form. It is closed all the same.
#[laravel::test(app = router_agent)]
async fn a_failed_join_keeps_a_mailpit_holder_closed_after_its_public_route_went(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    super::mailpit::seed_fleet_route(&s, "existing").await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let agent = s.bus.agent().unwrap();
    let closed = async || {
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK]);
    };
    Facing::PublicRoute.make(&s, "existing").await;
    agent.hold_kind(orbit_proto::action::VPN_CONVERGE);
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    agent.wait_for_held_receipt().await;
    refuses.set(Some("existing"));
    s.bus.release_held();
    let op = crate::api::tests::finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(op["status"], "failed", "{op}");
    refuses.set(None);
    let id = route_id("shop.example.test").await;
    db::sql("DELETE FROM routes WHERE id = ?1")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    restart(&s).await;
    closed().await;
    assert_idle(&s).await;

    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    closed().await;
    assert_idle(&s).await;
    closed().await;
}

/// A deactivation closed the owner, and the Router was away. The owner gets its last rule after the reason for it went.
#[laravel::test(app = router_agent)]
async fn a_deactivation_closes_an_owner_whose_public_route_went(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    Facing::PublicRoute.make(&s, "existing").await;
    front(&s, "router", "live.example.test").await;
    refuses.set(Some("router"));
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    assert_eq!(pending().await, ["router", "rule:existing"]);
    refuses.set(None);
    Facing::PublicRoute.end(&s, "existing").await;
    restart(&s).await;
    let closed = async || {
        let admits = admitted(&caddies, "existing", "existing.prod").await;
        assert_eq!(admits, [NETWORK]);
    };
    closed().await;
    assert_idle(&s).await;

    // It leaves the inactive Cluster, and its way back into it fails once that is active.
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let path = "/api/v1/clusters/1/activate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.activate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    closed().await;
    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    closed().await;
    assert_idle(&s).await;
}

/// The rule is the node's, not that of the site it had: one that comes later is as closed, also after a join that failed meanwhile.
#[laravel::test(app = router_agent)]
async fn a_closed_owner_keeps_its_rule_for_a_later_site(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    Facing::Ingress.make(&s, "existing").await;
    let op = detach_existing(&s).await;
    assert_eq!(op["status"], "succeeded", "{op}");
    Facing::Ingress.end(&s, "existing").await;
    let path = format!("/api/v1/routes/{}", route_id("existing.prod").await);
    let op = router_operation(&s, Method::DELETE, &path, None, "route.destroy").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    private_route(&s, "existing", "tool.orbit").await;
    *REFUSE_UPSTREAM.lock().unwrap() = Some(OVER_LAN);
    let op = join(&s, "existing").await;
    assert_eq!(op["error_code"], "route.probe_failed", "{op}");
    assert_idle(&s).await;

    // An inactive Cluster gives its members the names, and no rule.
    let path = "/api/v1/clusters/1/deactivate";
    let op = router_operation(&s, Method::POST, path, None, "cluster.deactivate").await;
    assert_eq!(op["status"], "succeeded", "{op}");
    let path = "/api/v1/clusters/1/nodes/existing";
    let (status, reply) = call(&s, Method::PUT, path, None).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    private_route(&s, "existing", "later.prod").await;
    let admits = admitted(&caddies, "existing", "later.prod").await;
    assert_eq!(admits, [NETWORK]);
    assert_idle(&s).await;
}

/// F9 on the way of the Router itself: a private site is proxied by the Router once it is on record. A strict member that denies the
/// Router gets no new one, before anything goes to its Caddy, and one with another domain keeps the site it has.
#[laravel::test(app = router_agent)]
async fn a_private_site_waits_until_its_member_admits_the_router(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    strict_member(&s).await;
    let settings = orbit_proto::RoleSettings {
        caddy_https_port: Some(8443),
        ..Default::default()
    };
    db::node_settings::set_settings("existing", &settings)
        .await
        .unwrap();
    let rule = deny(&s, LAN).await;
    db::sql("UPDATE firewall_rules SET port = '8443' WHERE id = ?1")
        .unwrap()
        .bind(rule)
        .statement()
        .await
        .unwrap();
    orbit_hub_core::firewall::exposures::refresh(&s).await;
    let existing = route_id("existing.prod").await;
    let create = async || {
        let body = Some(route_body("existing", "beside.prod"));
        router_operation(&s, Method::POST, "/api/v1/routes", body, "route.create").await
    };
    let rename = async || {
        let body = Some(json!({"domain": "renamed.prod"}));
        let path = format!("/api/v1/routes/{existing}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let agent = s.bus.agent().unwrap();
    let sites = || {
        let runs = agent.runs().into_iter();
        runs.filter(|run| {
            run.kind.starts_with("route.") || run.kind.starts_with("cluster.") || carries_zone(run)
        })
        .count()
    };
    let (orders, zone) = (sites(), zone_answer(&s).await);
    for op in [create().await, rename().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
        let error = op["error"].as_str().unwrap();
        assert!(error.contains("denies 8443/tcp"), "{error}");
    }
    assert_eq!((sites(), zone_answer(&s).await), (orders, zone));
    let kept = db::routes::get(existing).await.unwrap().unwrap();
    assert_eq!((&*kept.domain, &*kept.status), ("existing.prod", "active"));
    let refused = db::routes::by_domain("beside.prod").await.unwrap().unwrap();
    assert_eq!(refused.status, "failed");
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    // The way to another member is another matter.
    private_route(&s, "joining", "other.prod").await;

    admit(&s, rule).await;
    for op in [create().await, rename().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    let config = last_config(&s, "router");
    for name in ["renamed.prod", "beside.prod"] {
        assert_eq!(upstream(&config, name), "192.168.6.11:8443");
    }
}

/// A Router that missed its last configuration takes it before a new site is checked, so that the check is about the way its Caddy
/// will dial. When it has to keep the earlier one, a strict member refuses the site and Caddy gets nothing.
#[laravel::test(app = router_agent)]
async fn a_new_site_of_an_outdated_router_is_checked_by_its_next_dial(app: Application) {
    let _serial = LAN_TESTS.lock().await;
    let s = state(&app).await;
    two_owner_cluster(&s).await;
    let caddies = app.resolve::<Caddies>().await;
    let refuses = app.resolve::<Refuses>().await;
    let live = front(&s, "router", "live.example.test").await;
    let outside = "http://203.0.113.20:8080";
    let other = public_site(&s, "router", "other.example.test", outside).await;
    strict_member(&s).await;
    detached_behind_the_router(&s, &refuses, &[]).await;
    let rule = deny(&s, WIREGUARD).await;
    let create = async || {
        let body = json!({"node": "router", "domain": "next.example.test",
            "publication": "public", "upstream": "https://existing.prod"});
        router_operation(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(body),
            "route.create",
        )
        .await
    };
    let switch = async || {
        let body = Some(json!({"upstream": "https://existing.prod"}));
        let path = format!("/api/v1/routes/{other}");
        router_operation(&s, Method::PATCH, &path, body, "route.update").await
    };
    let orders = || {
        let runs = s.bus.agent().unwrap().runs().into_iter();
        runs.filter(|run| run.kind.starts_with("route.") || run.kind.starts_with("cluster."))
            .count()
    };
    let before = orders();
    for op in [create().await, switch().await] {
        assert_eq!(op["error_code"], "firewall.path_not_open", "{op}");
    }
    assert_eq!(orders(), before);
    let kept = db::routes::get(other).await.unwrap().unwrap();
    assert_eq!(kept.upstream.as_deref(), Some(outside));
    assert_eq!(dialled(&caddies, "router", live), OVER_LAN);
    assert_eq!(pending().await, ["router"]);

    admit(&s, rule).await;
    for op in [switch().await, create().await] {
        assert_eq!(op["status"], "succeeded", "{op}");
    }
    assert!(pending().await.is_empty());
    for id in [live, other, route_id("next.example.test").await] {
        assert_eq!(dialled(&caddies, "router", id), BY_NAME);
    }
}
