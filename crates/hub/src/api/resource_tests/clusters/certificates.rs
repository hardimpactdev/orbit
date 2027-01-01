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
const NODES: [(&str, &str); 3] = [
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

/// Answers as the nodes of [`routed_dev_nodes`] do. A probe gets what the Caddy at its address presents.
fn nodes(world: &Arc<World>, caddies: &Caddies) -> Application {
    let (endpoints, caddies) = (world.endpoints.clone(), caddies.clone());
    crate::app::testing_builder(move |state| {
        let caddies = caddies.clone();
        let agent = Agent::new_with_node(move |node, kind, params| {
            let answer = match kind {
                action::CLUSTER_ROUTER_PROBE => {
                    let Probes { probes } = serde_json::from_value(params.clone()).unwrap();
                    for probe in &probes {
                        let at = NODES.iter().find(|(address, _)| *address == probe.address);
                        let got = presents(&caddies, at.unwrap().1);
                        let trusted = match (probe.trust, &got) {
                            (Trust::Fleet, Ok(None)) | (Trust::Either, Ok(_)) => true,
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

#[test]
fn a_public_certificate_is_presented_by_whichever_node_answers_clients() {
    let world = World::new(TOKEN, "example.com");
    let caddies = Caddies::default();
    let app = nodes(&world, &caddies);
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
        let direct = Some(json!({"mode": "direct"}));
        cluster_change(&s, Method::PUT, MODE, direct, "cluster.mode_set").await;
        served_by(&s, route, "source").await;
        assert_eq!(presents(&caddies, "source"), Ok(Some(public)));
        assert_eq!(world.inner().issued, 1);

        // A Router would not trust what the node presents now, so the way back takes the node's own certificate first.
        let routed = json!({"mode": "router", "router": "router"});
        let (status, refused) = call(&s, Method::PUT, MODE, Some(routed.clone())).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"]["code"], "cluster.public_certificate");
        let set = issuer(&s, route, "orbit").await;
        assert_eq!(set["status"], "succeeded", "{set}");
        assert_eq!(presents(&caddies, "source"), Ok(None));
        cluster_change(&s, Method::PUT, MODE, Some(routed), "cluster.mode_set").await;
        let set = issuer(&s, route, "lets_encrypt").await;
        assert_eq!(set["result"]["served_by"], "router", "{set}");
        assert_eq!(world.inner().issued, 1);
        timer.abort();
    }));
}
