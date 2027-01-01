//! The public certificate of a private Route behind a Cluster Router: the node that answers clients presents it, and the Router's
//! way to the member stays under the Fleet Root CA.

use std::sync::Arc;

use orbit_hub_core::acme::fake::World;
use orbit_proto::{
    ActionError, action,
    cluster::{Probes, Trust},
    pki::{PublicCertificate, sha256_hex},
};

use super::*;
use crate::bus::{Bus, fake::Agent};

const TOKEN: &str = "synthetic-dns-token";
const DOMAIN: &str = "tool.example.com";
const NODES: [(&str, &str); 5] = [
    ("10.44.0.13:443", "fresh"),
    ("10.44.0.20:443", "edge"),
    ("10.44.0.10:443", "router"),
    ("10.44.0.11:443", "source"),
    ("10.44.0.12:443", "destination"),
];

fn leaf(certificate: &PublicCertificate) -> String {
    let chain = pem::parse_many(&certificate.chain).unwrap();
    sha256_hex(chain[0].contents())
}

/// The leaf that the Caddy of `node` presents for [`DOMAIN`] when the Hub sent one, as its own configuration decides it. None: one
/// under the Fleet Root CA. `Err`: it does not serve the name.
fn presents(caddies: &Caddies, node: &str) -> Result<Option<String>, ()> {
    let nodes = caddies.0.lock().unwrap();
    let (state, _) = nodes.get(node).ok_or(())?;
    if let Some(site) = state.sites.values().find(|site| site.domain == DOMAIN) {
        return Ok(site.certificate.as_ref().map(leaf));
    }
    let mut proxies = state.clusters.values().flat_map(|one| &one.proxies);
    let proxy = proxies.find(|proxy| proxy.domain == DOMAIN).ok_or(())?;
    Ok(proxy.certificate.as_ref().map(leaf))
}

/// Nodes whose Orbit Agent is from before public certificates: it drops the one it gets and trusts the Fleet Root CA alone.
type Outdated = Arc<std::sync::Mutex<Vec<&'static str>>>;

/// Answers as the nodes of [`routed_dev_nodes`] do. A probe gets what the Caddy at its address presents.
fn nodes(world: &Arc<World>, caddies: &Caddies, outdated: &Outdated) -> Application {
    let (endpoints, caddies) = (world.endpoints.clone(), caddies.clone());
    let outdated = Arc::clone(outdated);
    crate::app::testing_builder(move |state| {
        let caddies = caddies.clone();
        let outdated = Arc::clone(&outdated);
        let prepared = std::sync::atomic::AtomicBool::new(false);
        let agent = Agent::new_with_node(move |node, kind, params| {
            let answer = match kind {
                action::CLUSTER_ROUTER_PREPARE if node == "fresh" => {
                    prepared.store(true, std::sync::atomic::Ordering::SeqCst);
                    json!({})
                }
                action::CLUSTER_ROUTER_PROBE => {
                    let Probes { probes } = serde_json::from_value(params.clone()).unwrap();
                    // `fresh` has no CA before it is prepared. A current agent still says what it can, and an outdated one nothing.
                    let bare = node == "fresh" && !prepared.load(std::sync::atomic::Ordering::SeqCst);
                    if bare && (!probes.is_empty() || outdated.lock().unwrap().contains(&node)) {
                        return Err(ActionError::coded("pki.no_caddy", "no Fleet Root CA on the Router"));
                    }
                    if outdated.lock().unwrap().contains(&node) {
                        return Ok(json!({"probed": probes.len(), "direct_client_policy": true}));
                    }
                    for probe in &probes {
                        let at = NODES.iter().find(|(address, _)| *address == probe.address);
                        let got = presents(&caddies, at.unwrap().1);
                        let trusted = match (probe.trust, &got) {
                            (Trust::Fleet, Ok(None)) => true,
                            (Trust::Public, Ok(leaf)) => *leaf == probe.leaf_sha256,
                            _ => false,
                        };
                        if !trusted {
                            let why = format!("{} at {} presents {got:?}", probe.domain, probe.address);
                            return Err(ActionError::coded("route.probe_failed", why));
                        }
                    }
                    json!({"probed": probes.len(), "direct_client_policy": true, "public_certificates": true})
                }
                action::DNS_CONVERGE => json!({
                    "digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap()
                }),
                action::VPN_CONVERGE => json!({
                    "wireguard": {"public_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                    "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
                }),
                _ => json!({}),
            };
            caddies.take(node, kind, params);
            Ok(answer)
        });
        state.acme = Arc::new(endpoints.clone());
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
    .create()
}

async fn issuer(s: &TestState, route: i64, issuer: &str) -> Value {
    let path = format!("/api/v1/routes/{route}/certificate");
    let body = Some(json!({"issuer": issuer}));
    router_operation(s, Method::PUT, &path, body, "route.certificate_set").await
}

async fn cluster_change(
    s: &TestState,
    method: Method,
    path: &str,
    body: Option<Value>,
    kind: &str,
) {
    let done = router_operation(s, method, path, body, kind).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// Waits until `node` proved the certificate of `route`.
async fn served_by(s: &TestState, route: i64, node: &str) {
    for _ in 0..200 {
        let (_, shown) = call(s, Method::GET, &format!("/api/v1/routes/{route}"), None).await;
        if shown["data"]["certificate"]["served_by"] == node {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{node} never proved the certificate");
}

/// The Router at which the private DNS has clients look for [`DOMAIN`].
async fn led_to() -> Vec<String> {
    let answers = db::vpn::cluster_answers().await.unwrap();
    let answers = answers
        .iter()
        .filter(|one| one.names.iter().any(|name| name == DOMAIN));
    answers.map(|one| one.router_address.to_string()).collect()
}

/// The private custom proxy Route [`DOMAIN`] on `source`, with a public certificate that the Router presents.
async fn public_route(s: &TestState) -> i64 {
    let route = private_route(s).await;
    let zone = Some(json!({"provider": "cloudflare", "token": TOKEN}));
    let (status, reply) = call(s, Method::PUT, "/api/v1/acme/zones/example.com", zone).await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let set = issuer(s, route, "lets_encrypt").await;
    assert_eq!(set["status"], "succeeded", "{set}");
    assert_eq!(set["result"]["served_by"], "router");
    route
}

/// The private custom proxy Route [`DOMAIN`] on `source`, as every one starts: with a certificate of its nodes' own.
async fn private_route(s: &TestState) -> i64 {
    routed_dev_nodes(s).await;
    db::sql("UPDATE vpn SET imported_domains = ?1")
        .unwrap()
        .bind(json!([DOMAIN]).to_string())
        .update()
        .await
        .unwrap();
    let body = json!({"domain": DOMAIN, "node": "source", "upstream": "http://127.0.0.1:9000"});
    let made = router_operation(
        s,
        Method::POST,
        "/api/v1/routes",
        Some(body),
        "route.create",
    )
    .await;
    assert_eq!(made["status"], "succeeded", "{made}");
    made["input"]["route_id"].as_i64().unwrap()
}

/// Every change that would lead clients straight to the member, which has no public certificate to show them.
#[test]
fn no_cluster_change_leads_clients_of_a_public_certificate_to_a_fleet_one() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let app = nodes(&world, &caddies, &Outdated::default());
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let route = public_route(&s).await;
        assert_eq!(led_to().await, ["10.44.0.10"]);
        let runs = agent.runs().len();
        let force = || Some(json!({"force": true}));
        for (method, path, body) in [
            (Method::PUT, MODE, Some(json!({"mode": "direct"}))),
            (Method::POST, "/api/v1/clusters/1/deactivate", None),
            (Method::DELETE, "/api/v1/clusters/1/nodes/source", force()),
            // The member as its own Router would have to show the certificate before its clients come.
            (Method::PUT, "/api/v1/clusters/1/router/source", None),
        ] {
            refuse(
                &s,
                method,
                path,
                body,
                StatusCode::CONFLICT,
                "cluster.public_certificate",
            )
            .await;
        }
        assert_eq!(agent.runs().len(), runs, "a refused change reaches no node");
        assert_eq!(led_to().await, ["10.44.0.10"]);
        // A member without such a Route leaves as before.
        let path = "/api/v1/clusters/1/nodes/destination";
        cluster_change(&s, Method::DELETE, path, force(), "cluster.node_remove").await;
        // With the node's own certificate back, so does everything else.
        assert_eq!(issuer(&s, route, "orbit").await["status"], "succeeded");
        let direct = Some(json!({"mode": "direct"}));
        cluster_change(&s, Method::PUT, MODE, direct, "cluster.mode_set").await;
    }));
}

#[test]
fn another_router_proves_the_public_certificate_before_clients_come() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let outdated = Outdated::default();
    let app = nodes(&world, &caddies, &outdated);
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let route = public_route(&s).await;
        let public = presents(&caddies, "router").unwrap().unwrap();
        let path = "/api/v1/clusters/1/router/destination";

        outdated.lock().unwrap().push("destination");
        let done = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            done["error_code"], "route.certificate_unsupported",
            "{done}"
        );
        assert_eq!(led_to().await, ["10.44.0.10"]);
        let cluster = clusters::get(1).await.unwrap().unwrap();
        assert_eq!(cluster.active_router(), Some("router"));
        assert_eq!(presents(&caddies, "router"), Ok(Some(public.clone())));

        outdated.lock().unwrap().clear();
        let before = agent.runs().len();
        let done = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(led_to().await, ["10.44.0.12"]);
        let runs = agent.runs().split_off(before);
        let proof = runs.iter().position(|run| {
            run.kind == action::CLUSTER_ROUTER_PROBE
                && run.node == "destination"
                && run.params["probes"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|probe| {
                        probe["address"] == "10.44.0.12:443"
                            && probe["trust"] == "public"
                            && probe["leaf_sha256"] == *public
                    })
        });
        let dns = runs.iter().position(|run| {
            let zone = if run.kind == action::DNS_CONVERGE {
                &run.params["zone"]
            } else {
                &run.params["dns"]
            };
            zone["records"][DOMAIN] == "10.44.0.12"
        });
        assert!(
            proof.expect("a proof") < dns.expect("a DNS answer"),
            "{runs:?}"
        );
        // The way from the Router to the member stays under the Fleet Root CA alone.
        let upstream = runs
            .iter()
            .filter(|run| run.kind == action::CLUSTER_ROUTER_PROBE);
        let mut upstream = upstream.flat_map(|run| run.params["probes"].as_array().unwrap());
        let upstream = upstream
            .find(|probe| probe["address"] == "10.44.0.11:443")
            .unwrap();
        assert_eq!(upstream.get("trust"), None);
        assert_eq!(presents(&caddies, "source"), Ok(None));
        assert_eq!(route, 1);
    }));
}

/// A member without any role has no CA and no Caddy until it is prepared as the Router.
#[test]
fn a_fresh_member_becomes_the_router_once_it_proved_the_public_certificate() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let outdated = Outdated::default();
    let app = nodes(&world, &caddies, &outdated);
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        public_route(&s).await;
        let now = Utc::now();
        node("fresh", None).await;
        db::vpn::set_wireguard_ip("fresh", Some("10.44.0.13".parse().unwrap()))
            .await
            .unwrap();
        db::record_seal_key("fresh", &agent.seal_key("fresh"))
            .await
            .unwrap();
        crate::presence::test_seen("fresh", "0.1.0", now)
            .await
            .unwrap();
        clusters::add_member(1, "fresh", now).await.unwrap();
        let public = presents(&caddies, "router").unwrap().unwrap();
        let path = "/api/v1/clusters/1/router/fresh";
        let orders = |from: usize| {
            let runs = agent.runs().split_off(from);
            runs.into_iter()
                .filter(|run| run.node == "fresh")
                .collect::<Vec<_>>()
        };

        outdated.lock().unwrap().push("fresh");
        let before = agent.runs().len();
        let done = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            done["error_code"], "route.certificate_unsupported",
            "{done}"
        );
        assert!(
            orders(before)
                .iter()
                .all(|run| run.kind == action::CLUSTER_ROUTER_PROBE)
        );
        assert_eq!(led_to().await, ["10.44.0.10"]);
        let cluster = clusters::get(1).await.unwrap().unwrap();
        assert_eq!(cluster.active_router(), Some("router"));
        assert_eq!(presents(&caddies, "router"), Ok(Some(public.clone())));

        outdated.lock().unwrap().clear();
        let before = agent.runs().len();
        cluster_change(&s, Method::PUT, path, None, "cluster.router_set").await;
        assert_eq!(led_to().await, ["10.44.0.13"]);
        assert_eq!(presents(&caddies, "fresh"), Ok(Some(public.clone())));
        // It says that it can, is prepared, gets the certificate and proves that one.
        let fresh = orders(before);
        let kinds: Vec<_> = fresh.iter().map(|run| &*run.kind).take(4).collect();
        assert_eq!(
            kinds,
            [
                action::CLUSTER_ROUTER_PROBE,
                action::CLUSTER_ROUTER_PREPARE,
                action::CLUSTER_CADDY_CONFIGURE,
                action::CLUSTER_ROUTER_PROBE
            ]
        );
        assert_eq!(fresh[0].params["probes"], json!([]));
        let proofs = fresh[3].params["probes"].as_array().unwrap();
        let proof = proofs
            .iter()
            .find(|probe| probe["address"] == "10.44.0.13:443")
            .unwrap();
        assert_eq!(
            (&proof["trust"], &proof["leaf_sha256"]),
            (&json!("public"), &json!(public))
        );
    }));
}

/// Selecting a Router for an inactive Cluster prepares and records it for later. One that could not serve the Cluster's Routes then
/// is refused now.
#[test]
fn an_inactive_cluster_takes_no_router_that_cannot_present_its_public_certificate() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let outdated = Outdated::default();
    let app = nodes(&world, &caddies, &outdated);
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let route = public_route(&s).await;
        assert_eq!(issuer(&s, route, "orbit").await["status"], "succeeded");
        let path = "/api/v1/clusters/1/deactivate";
        cluster_change(&s, Method::POST, path, None, "cluster.deactivate").await;
        let path = "/api/v1/clusters/1/router/destination";
        outdated.lock().unwrap().push("destination");
        let router = async || clusters::get(1).await.unwrap().unwrap().router;

        // The member answers its clients itself now.
        let set = issuer(&s, route, "lets_encrypt").await;
        assert_eq!(set["result"]["served_by"], "source", "{set}");
        assert_eq!(router().await.as_deref(), Some("router"));
        let before = agent.runs().len();
        let done = router_operation(&s, Method::PUT, path, None, "cluster.router_set").await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(
            done["error_code"], "route.certificate_unsupported",
            "{done}"
        );
        let runs = agent.runs().split_off(before);
        assert!(
            runs.iter()
                .all(|run| run.kind == action::CLUSTER_ROUTER_PROBE),
            "{runs:?}"
        );
        assert_eq!(router().await.as_deref(), Some("router"));
        assert!(led_to().await.is_empty());

        // An able one is prepared and recorded, and clients stay where they are.
        outdated.lock().unwrap().clear();
        let before = agent.runs().len();
        cluster_change(&s, Method::PUT, path, None, "cluster.router_set").await;
        let kinds: Vec<_> = agent
            .runs()
            .split_off(before)
            .into_iter()
            .map(|run| run.kind)
            .collect();
        assert_eq!(
            kinds,
            [action::CLUSTER_ROUTER_PROBE, action::CLUSTER_ROUTER_PREPARE]
        );
        assert_eq!(router().await.as_deref(), Some("destination"));
        assert!(led_to().await.is_empty());
        assert!(presents(&caddies, "source").unwrap().is_some());

        // Without a public certificate nobody asks, and an older agent will do.
        assert_eq!(issuer(&s, route, "orbit").await["status"], "succeeded");
        outdated.lock().unwrap().push("router");
        let before = agent.runs().len();
        let path = "/api/v1/clusters/1/router/router";
        cluster_change(&s, Method::PUT, path, None, "cluster.router_set").await;
        let kinds: Vec<_> = agent
            .runs()
            .split_off(before)
            .into_iter()
            .map(|run| run.kind)
            .collect();
        assert_eq!(kinds, [action::CLUSTER_ROUTER_PREPARE]);
    }));
}

/// A Route that always had its nodes' own certificate has no issued one on record. A reset that nobody can prove yet is as much of
/// a promise as any other.
#[test]
fn a_reset_during_an_outage_is_proved_later_without_any_certificate_ever_issued() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let app = nodes(&world, &caddies, &Outdated::default());
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        let route = private_route(&s).await;
        crate::presence::test_go_offline(&s, "router", Utc::now()).await;
        let set = issuer(&s, route, "orbit").await;
        assert_eq!(set["status"], "succeeded", "{set}");
        assert_eq!(set["result"]["served_by"], Value::Null);
        let shown = async || {
            let path = format!("/api/v1/routes/{route}");
            call(&s, Method::GET, &path, None).await.1["data"]["certificate"].take()
        };
        let pending = shown().await;
        assert_eq!(
            (&pending["issuer"], &pending["served_by"]),
            (&json!("orbit"), &Value::Null),
            "{pending}"
        );

        let timer = laravel::task::spawn(crate::api::routes::certificate::run((*s).clone()));
        let before = agent.runs().len();
        crate::presence::test_come_online(&s, "router", Utc::now())
            .await
            .unwrap();
        for _ in 0..200 {
            if shown().await.is_null() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(shown().await, Value::Null, "the Router proved it");
        let runs = agent.runs().split_off(before);
        let mut proofs = runs
            .iter()
            .filter(|run| run.kind == action::CLUSTER_ROUTER_PROBE && run.node == "router");
        let proof = &proofs.next().expect("a proof").params["probes"][0];
        assert_eq!(proof["address"], "10.44.0.10:443");
        assert_eq!(proof.get("trust"), None, "under the Fleet Root CA alone");
        assert_eq!(presents(&caddies, "router"), Ok(None));
        assert_eq!(world.inner().accounts, 0, "nobody asked the authority");
        timer.abort();
    }));
}

/// The Router is gone for good, so no Cluster change can wait for it. The issuer goes back on record without it, the Cluster goes on
/// without a Router, and the member then proves what it presents.
#[test]
fn a_dead_router_does_not_hold_the_certificate_or_the_cluster() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let app = nodes(&world, &caddies, &Outdated::default());
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let route = public_route(&s).await;
        crate::presence::test_go_offline(&s, "router", Utc::now()).await;
        let path = format!("/api/v1/routes/{route}/certificate");
        let body = Some(json!({"issuer": "lets_encrypt"}));
        refuse(
            &s,
            Method::PUT,
            &path,
            body,
            StatusCode::CONFLICT,
            "route.executor_unavailable",
        )
        .await;
        let set = issuer(&s, route, "orbit").await;
        assert_eq!(set["status"], "succeeded", "{set}");
        assert_eq!(set["result"]["served_by"], Value::Null);
        let shown = async || {
            let path = format!("/api/v1/routes/{route}");
            call(&s, Method::GET, &path, None).await.1["data"]["certificate"].take()
        };
        assert_eq!(shown().await["issuer"], "orbit", "nobody proved it yet");

        let timer = laravel::task::spawn(crate::api::routes::certificate::run((*s).clone()));
        let path = "/api/v1/clusters/1/deactivate";
        cluster_change(&s, Method::POST, path, None, "cluster.deactivate").await;
        for _ in 0..200 {
            if shown().await.is_null() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert_eq!(
            shown().await,
            Value::Null,
            "the member proved its own certificate"
        );
        assert_eq!(presents(&caddies, "source"), Ok(None));
        timer.abort();
    }));
}

/// An ingress on its own, whose web ports the whole internet reaches. What its real Caddy configuration does with a visitor is what
/// counts here.
#[test]
fn an_ingress_open_to_the_internet_answers_a_public_certificate_to_wireguard_alone() {
    let (world, caddies) = (World::new(TOKEN, "example.com"), Caddies::default());
    let app = nodes(&world, &caddies, &Outdated::default());
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        // A Cluster's Router keeps the rules it has. `edge` is in no Cluster.
        public_route(&s).await;
        let now = Utc::now();
        node("edge", None).await;
        db::vpn::set_wireguard_ip("edge", Some("10.44.0.20".parse().unwrap())).await.unwrap();
        db::set_role("edge", "ingress", "active", now).await.unwrap();
        db::record_seal_key("edge", &s.bus.agent().unwrap().seal_key("edge")).await.unwrap();
        crate::presence::test_seen("edge", "0.1.0", now).await.unwrap();
        let routed = issuer(&s, 1, "orbit").await;
        assert_eq!(routed["status"], "succeeded", "{routed}");
        db::sql("UPDATE routes SET domain = 'moved.orbit' WHERE id = 1").unwrap().update().await.unwrap();

        let mut routes = Vec::new();
        for (domain, publication) in [(DOMAIN, "private"), ("docs.orbit", "private"), ("www.example.com", "public")] {
            let body = json!({"domain": domain, "publication": publication, "node": "edge", "upstream": "http://127.0.0.1:9000"});
            let made = router_operation(&s, Method::POST, "/api/v1/routes", Some(body), "route.create").await;
            assert_eq!(made["status"], "succeeded", "{made}");
            routes.push(made["input"]["route_id"].as_i64().unwrap());
        }
        let site = |route: i64| caddies.site("edge", route).pop().unwrap().unwrap();
        let before = routes.iter().map(|route| site(*route)).collect::<Vec<_>>();
        let set = issuer(&s, routes[0], "lets_encrypt").await;
        assert_eq!(set["status"], "succeeded", "{set}");
        assert_eq!(set["result"]["served_by"], "edge");

        // The first thing the site does is to close every connection from outside WireGuard, and only then comes the upstream.
        let guarded = site(routes[0]);
        let wireguard = crate::access::WireGuardNetwork::configured().cidr();
        let inside = guarded["handle"][0]["routes"].as_array().unwrap();
        assert_eq!(
            inside[0]["match"],
            json!([{"not": [{"client_ip": {"ranges": [wireguard]}}]}])
        );
        assert_eq!(inside[0]["handle"], json!([{"handler": "static_response", "abort": true}]));
        assert_eq!(inside[0]["terminal"], true);
        assert_eq!(inside[1..], before[0]["handle"][0]["routes"].as_array().unwrap()[..]);
        assert_eq!([site(routes[1]), site(routes[2])], before[1..]);
    }));
}

#[test]
fn a_public_certificate_is_presented_by_whichever_node_answers_clients() {
    let world = World::new(TOKEN, "example.com");
    let caddies = Caddies::default();
    let app = nodes(&world, &caddies, &Outdated::default());
    laravel::testing::__run(app.scope(async || {
        world.serve();
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        routed_dev_nodes(&s).await;
        db::sql("UPDATE vpn SET imported_domains = ?1")
            .unwrap()
            .bind(json!([DOMAIN]).to_string())
            .update()
            .await
            .unwrap();
        let made = router_operation(
            &s,
            Method::POST,
            "/api/v1/routes",
            Some(json!({"domain": DOMAIN, "node": "source", "upstream": "http://127.0.0.1:9000"})),
            "route.create",
        )
        .await;
        assert_eq!(made["status"], "succeeded", "{made}");
        let route = made["input"]["route_id"].as_i64().unwrap();
        assert_eq!(presents(&caddies, "router"), Ok(None));
        let zone = Some(json!({"provider": "cloudflare", "token": TOKEN}));
        let (status, reply) = call(&s, Method::PUT, "/api/v1/acme/zones/example.com", zone).await;
        assert_eq!(status, StatusCode::OK, "{reply}");

        // Clients reach the Router, so it gets the certificate. The serving node gets no order at all.
        let before = (agent.runs().len(), caddies.proxy("router", DOMAIN));
        let set = issuer(&s, route, "lets_encrypt").await;
        assert_eq!(set["status"], "succeeded", "{set}");
        assert_eq!(set["result"]["served_by"], "router");
        let public = db::certificates::get(route)
            .await
            .unwrap()
            .unwrap()
            .public
            .unwrap()
            .leaf_sha256;
        assert_eq!(presents(&caddies, "router"), Ok(Some(public.clone())));
        assert_eq!(presents(&caddies, "source"), Ok(None));
        assert_eq!(caddies.proxy("router", DOMAIN), before.1);
        let runs = agent.runs();
        assert!(
            runs[before.0..].iter().all(|run| run.node != "source"),
            "{runs:?}"
        );

        // Another Router, and then none: the certificate goes where clients go, and nobody orders a new one.
        let timer = laravel::task::spawn(crate::api::routes::certificate::run((*s).clone()));
        let path = "/api/v1/clusters/1/router/destination";
        cluster_change(&s, Method::PUT, path, None, "cluster.router_set").await;
        served_by(&s, route, "destination").await;
        assert_eq!(presents(&caddies, "destination"), Ok(Some(public.clone())));
        assert_eq!(presents(&caddies, "source"), Ok(None));
        assert_eq!(world.inner().issued, 1);
        timer.abort();
    }));
}
