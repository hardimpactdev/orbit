use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_hub_core::acme::fake::World;
use orbit_hub_test_support::{assert_operations_hold_none_of, online_node};
use orbit_proto::{ActionError, pki};
use serde_json::Value;

use super::*;
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::{Bus, fake::Agent};

const TOKEN: &str = "synthetic-dns-token";
const DOMAIN: &str = "tool.example.com";
const ZONE: &str = "/api/v1/acme/zones/example.com";

/// What the node's Caddy presents, by domain: the leaf the Hub sent, or none for one of its own.
#[derive(Default)]
struct Node {
    sites: BTreeMap<String, Option<String>>,
    /// An Orbit Agent from before public certificates.
    outdated: bool,
    /// Caddy refuses a configuration with a public certificate.
    refuses: bool,
    /// Clients do not get what Caddy took.
    unproved: bool,
}

impl Node {
    fn answer(&mut self, kind: &str, params: &Value) -> Result<Value, ActionError> {
        match kind {
            action::ROUTE_CADDY_CONVERGE => {
                let sites = params["sites"].as_array().unwrap();
                let leaf = |site: &Value| {
                    site["certificate"]["chain"].as_str().map(|chain| {
                        let leaf = ::pem::parse_many(chain).unwrap().remove(0);
                        pki::sha256_hex(leaf.contents())
                    })
                };
                let sites: BTreeMap<_, _> = sites
                    .iter()
                    .map(|site| (site["domain"].as_str().unwrap().to_owned(), leaf(site)))
                    .collect();
                if self.refuses && sites.values().any(Option::is_some) {
                    return Err(ActionError::coded("caddy.load_failed", "synthetic refusal"));
                }
                self.sites = sites;
                Ok(json!({"applied": "loaded"}))
            }
            action::CLUSTER_ROUTER_PROBE => {
                let Probes { probes } = serde_json::from_value(params.clone()).unwrap();
                if self.outdated {
                    return Ok(json!({"probed": probes.len(), "direct_client_policy": true}));
                }
                for probe in &probes {
                    assert_eq!(probe.address, "10.44.0.9:443");
                    let presents = self.sites.get(&probe.domain).cloned().flatten();
                    let proved = match probe.trust {
                        Trust::Public => {
                            probe.leaf_sha256.is_some() && probe.leaf_sha256 == presents
                        }
                        Trust::Fleet => presents.is_none(),
                        Trust::Either => false,
                    };
                    if !proved || self.unproved {
                        return Err(ActionError::coded("route.probe_failed", "synthetic proof"));
                    }
                }
                Ok(
                    json!({"probed": probes.len(), "direct_client_policy": true, "public_certificates": true}),
                )
            }
            _ => Ok(json!({})),
        }
    }
}

struct Fixture {
    state: TestState,
    world: Arc<World>,
    agent: Arc<Agent>,
    node: Arc<Mutex<Node>>,
    route: i64,
}

impl Fixture {
    fn node(&self) -> std::sync::MutexGuard<'_, Node> {
        self.node.lock().unwrap()
    }

    async fn authorize(&self) {
        let body = json!({"provider": "cloudflare", "token": TOKEN});
        let (status, reply) = call(&self.state, Method::PUT, ZONE, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["zone"], "example.com");
        assert!(!reply.to_string().contains(TOKEN));
    }

    /// The finished `route:certificate:set` to `issuer`.
    async fn set(&self, issuer: &str) -> Value {
        let path = format!("/api/v1/routes/{}/certificate", self.route);
        let body = json!({"issuer": issuer});
        let (status, reply) = call(&self.state, Method::PUT, &path, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        assert_eq!(reply["data"]["kind"], "route.certificate_set");
        finished(&self.state, reply["data"]["id"].as_str().unwrap()).await
    }

    async fn refused(&self, method: Method, path: &str, body: Value) -> Value {
        let (status, reply) = call(&self.state, method, path, Some(body)).await;
        assert!(status.is_client_error(), "{reply}");
        reply["error"]["code"].clone()
    }

    async fn shown(&self) -> Value {
        let path = format!("/api/v1/routes/{}", self.route);
        call(&self.state, Method::GET, &path, None).await.1["data"].take()
    }

    fn presents(&self) -> Option<String> {
        self.node().sites[DOMAIN].clone()
    }

    fn orders(&self, kind: &str) -> usize {
        self.agent
            .runs()
            .iter()
            .filter(|run| run.kind == kind)
            .count()
    }

    async fn leaf(&self) -> String {
        let stored = certificates::get(self.route).await.unwrap();
        stored.unwrap().leaf_sha256
    }
}

async fn proxy(domain: &str, publication: &str) -> i64 {
    let new = rdb::NewRoute {
        domain: domain.into(),
        publication: publication.into(),
        node: "edge".into(),
        instance_id: None,
        web_root: None,
        upstream: Some("http://10.0.0.9:8080".into()),
    };
    let id = rdb::insert(&new, Utc::now()).await.unwrap().unwrap();
    rdb::set_status(id, "active", Utc::now()).await.unwrap();
    id
}

/// A node `edge` that serves the private proxy Route [`DOMAIN`] and another private one.
fn with_route(test: impl AsyncFnOnce(Fixture)) {
    let world = World::new(TOKEN, "example.com");
    let node = Arc::<Mutex<Node>>::default();
    let agent = {
        let node = Arc::clone(&node);
        Agent::new(move |kind, params| node.lock().unwrap().answer(kind, params))
    };
    let (endpoints, bus_agent) = (world.endpoints.clone(), Arc::clone(&agent));
    let builder = orbit_hub_test_support::builder(move |state| {
        state.acme = Arc::new(endpoints.clone());
        state.bus = Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(Arc::clone(&bus_agent)),
        );
    });
    let app: Application =
        orbit_hub_test_support::with_routes(builder, crate::api::routes::routes).create();
    laravel::testing::__run(app.scope(async || {
        world.serve();
        online_node(&agent, "edge", &["ingress"]).await;
        let address = "10.44.0.9".parse().unwrap();
        db::vpn::set_wireguard_ip("edge", Some(address))
            .await
            .unwrap();
        // The fleet answers this name on WireGuard alone.
        let vpn = db::vpn::Settings {
            address: "10.44.0.1/24".into(),
            listen_port: 51820,
            endpoint: None,
            domain: "orbit".into(),
            hub_node: None,
            imported_domains: vec![DOMAIN.into()],
            zone_digest: None,
            applied_input: None,
            peer_policy: None,
            converged_at: None,
        };
        db::vpn::set_settings(&vpn, Utc::now()).await.unwrap();
        let route = proxy(DOMAIN, "private").await;
        proxy("docs.orbit", "private").await;
        let state = state(&app).await;
        test(Fixture {
            state,
            world,
            agent,
            node,
            route,
        })
        .await;
    }));
}

#[test]
fn a_private_route_gets_a_public_certificate_and_gives_it_back() {
    with_route(async |f| {
        f.authorize().await;
        let before = f.shown().await;
        assert_eq!(before["certificate"], Value::Null);

        let done = f.set("lets_encrypt").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["served_by"], "edge");
        assert_eq!(done["result"]["ordered"], true);
        assert_eq!(f.presents(), Some(f.leaf().await));
        // No other Route presents it, and nothing else about this one changed.
        assert_eq!(f.node().sites["docs.orbit"], None);
        let mut shown = f.shown().await;
        assert_eq!(shown["certificate"]["issuer"], "lets_encrypt");
        assert_eq!(shown["certificate"]["served_by"], "edge");
        assert_eq!(shown["certificate"]["error_code"], Value::Null);
        for changed in ["certificate", "updated_at"] {
            shown[changed] = before[changed].clone();
        }
        assert_eq!(shown, before);
        assert_eq!(shown["publication"], "private");
        assert!(f.world.inner().records.is_empty());

        // The token stays on the Hub, and the key goes to the node sealed.
        assert!(
            f.agent
                .runs()
                .iter()
                .all(|run| !run.params.to_string().contains(TOKEN))
        );
        let wire = f.agent.wire_orders();
        let wire = wire
            .iter()
            .map(|one| serde_json::to_string(&one.order).unwrap());
        assert!(wire.into_iter().all(|order| !order.contains("PRIVATE KEY")));
        assert_operations_hold_none_of(&[TOKEN, "PRIVATE KEY", "BEGIN CERTIFICATE"]).await;
        for column in [
            "SELECT private_key FROM route_certificates",
            "SELECT token FROM acme_zones",
        ] {
            let stored: String = db::sql(column).unwrap().scalar().await.unwrap().unwrap();
            assert!(!stored.contains("PRIVATE KEY") && !stored.contains(TOKEN));
        }

        // What would leave it without its name or its zone is refused, and another upstream is fine.
        let path = format!("/api/v1/routes/{}", f.route);
        for body in [
            json!({"domain": "new.orbit"}),
            json!({"publication": "public"}),
        ] {
            let code = f.refused(Method::PATCH, &path, body).await;
            assert_eq!(code, "route.certificate_active");
        }
        assert_eq!(
            f.refused(Method::DELETE, ZONE, json!({})).await,
            "acme.zone_in_use"
        );
        let body = json!({"upstream": "http://10.0.0.9:9090"});
        let (status, reply) = call(&f.state, Method::PATCH, &path, Some(body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let moved = finished(&f.state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(moved["status"], "succeeded", "{moved}");
        assert_eq!(f.shown().await["certificate"]["served_by"], "edge");

        let done = f.set("orbit").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(f.presents(), None);
        assert_eq!(f.shown().await["certificate"], Value::Null);

        // The stored certificate still serves: the authority is not asked again.
        let done = f.set("lets_encrypt").await;
        assert_eq!(done["result"]["ordered"], false, "{done}");
        assert_eq!(f.presents(), Some(f.leaf().await));
        assert_eq!(f.world.inner().issued, 1);
    });
}

#[test]
fn a_route_that_cannot_have_one_is_refused_before_anything_starts() {
    with_route(async |f| {
        let path = |id: i64| format!("/api/v1/routes/{id}/certificate");
        let public = json!({"issuer": "lets_encrypt"});
        let code = f.refused(Method::PUT, &path(f.route), public.clone()).await;
        assert_eq!(code, acme::ZONE_MISSING);
        f.authorize().await;
        let open = proxy("www.example.com", "public").await;
        let code = f.refused(Method::PUT, &path(open), public.clone()).await;
        assert_eq!(code, UNSUPPORTED);
        // A name under the Hub's suffix is in no public zone.
        let code = f
            .refused(Method::PUT, &path(f.route + 1), public.clone())
            .await;
        assert_eq!(code, acme::ZONE_MISSING);
        assert_eq!(f.refused(Method::PUT, &path(99), public).await, "not_found");
        for body in [
            json!({"issuer": "zerossl"}),
            json!({}),
            json!({"issuer": "orbit", "a": 1}),
        ] {
            let code = f.refused(Method::PUT, &path(f.route), body).await;
            assert_eq!(code, "validation.failed");
        }
        assert!(f.agent.runs().is_empty());
        assert_eq!(f.world.inner().accounts, 0);
    });
}

#[test]
fn a_failed_attempt_leaves_the_node_with_what_it_had() {
    with_route(async |f| {
        f.authorize().await;
        // An outdated agent would present its own certificate all the same: nothing is ordered for it.
        f.node().outdated = true;
        assert_eq!(f.set("lets_encrypt").await["error_code"], UNSUPPORTED);
        assert_eq!(f.world.inner().accounts, 0);
        f.node().outdated = false;

        f.world.inner().refuses_records = true;
        assert_eq!(f.set("lets_encrypt").await["error_code"], acme::DNS_FAILED);
        f.world.inner().refuses_records = false;
        f.world.inner().refuses_proofs = true;
        assert_eq!(
            f.set("lets_encrypt").await["error_code"],
            acme::ORDER_FAILED
        );
        f.world.inner().refuses_proofs = false;
        assert_eq!(f.orders(action::ROUTE_CADDY_CONVERGE), 0);
        assert_eq!(f.shown().await["certificate"], Value::Null);

        // The node refuses it, or clients do not get it: the Route is as it was.
        f.node().refuses = true;
        assert_eq!(
            f.set("lets_encrypt").await["error_code"],
            "caddy.load_failed"
        );
        f.node().refuses = false;
        f.node().unproved = true;
        assert_eq!(
            f.set("lets_encrypt").await["error_code"],
            "route.probe_failed"
        );
        f.node().unproved = false;
        assert_eq!(f.presents(), None);
        assert_eq!(f.shown().await["certificate"], Value::Null);
        assert_operations_hold_none_of(&[TOKEN, "PRIVATE KEY"]).await;

        // The certificate of the first of these attempts is not lost.
        let done = f.set("lets_encrypt").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(f.world.inner().issued, 1);

        // Giving it back can fail as well, and then clients go on getting it.
        f.node().unproved = true;
        assert_eq!(f.set("orbit").await["error_code"], "route.probe_failed");
        assert_eq!(f.presents(), Some(f.leaf().await));
        assert_eq!(f.shown().await["certificate"]["served_by"], "edge");
    });
}

/// Waits until `done` holds for what the Route shows of its certificate.
async fn until(f: &Fixture, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..200 {
        let shown = f.shown().await["certificate"].take();
        if done(&shown) {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the certificate never got there: {}", f.shown().await);
}

/// Has the timer see the stored certificate with `days` of its 90 left and no wait after a failure.
async fn age(f: &Fixture, days: i64) {
    let now = Utc::now();
    db::sql("UPDATE route_certificates SET not_before = ?2, not_after = ?3, retry_at = NULL WHERE route_id = ?1")
        .unwrap()
        .bind(f.route)
        .bind(db::ts(now - TimeDelta::days(90 - days)))
        .bind(db::ts(now + TimeDelta::days(days)))
        .update()
        .await
        .unwrap();
    certificates::changed();
}

#[test]
fn the_hub_renews_on_its_own_and_a_failed_renewal_keeps_the_certificate() {
    with_route(async |f| {
        f.authorize().await;
        assert_eq!(f.set("lets_encrypt").await["status"], "succeeded");
        let first = f.leaf().await;
        let timer = laravel::task::spawn(run((*f.state).clone()));

        // The authority does not take the proof: clients still get the first one, and the Route says why.
        f.world.inner().refuses_proofs = true;
        age(&f, 29).await;
        let shown = until(&f, |shown| !shown["error_code"].is_null()).await;
        assert_eq!(shown["error_code"], acme::ORDER_FAILED);
        assert_eq!(shown["served_by"], "edge");
        let retry: DateTime<Utc> = shown["retry_at"].as_str().unwrap().parse().unwrap();
        assert!(retry > Utc::now() + TimeDelta::hours(5));
        assert_eq!(f.presents().as_deref(), Some(&*first));
        f.world.inner().refuses_proofs = false;

        // The node does not take the new one: the first comes back, also in the records.
        f.node().unproved = true;
        age(&f, 28).await;
        let shown = until(&f, |shown| shown["error_code"] == "route.probe_failed").await;
        assert_eq!(shown["served_by"], "edge");
        assert_eq!(f.leaf().await, first);
        assert_eq!(f.presents().as_deref(), Some(&*first));
        f.node().unproved = false;

        age(&f, 27).await;
        let renewed = until(&f, |shown| {
            shown["error_code"].is_null()
                && shown["renews_at"].as_str().is_some_and(|at| {
                    at.parse::<DateTime<Utc>>().unwrap() > Utc::now() + TimeDelta::days(50)
                })
                && shown["served_by"] == "edge"
        })
        .await;
        assert_eq!(renewed["issuer"], "lets_encrypt");
        let second = f.leaf().await;
        assert_ne!(second, first);
        assert_eq!(f.presents(), Some(second));
        let kinds =
            db::sql("SELECT COUNT(*) FROM operations WHERE kind = 'route.certificate_renew'");
        let renewals: i64 = kinds.unwrap().scalar().await.unwrap().unwrap();
        assert_eq!(renewals, 3);
        assert_operations_hold_none_of(&[TOKEN, "PRIVATE KEY"]).await;
        timer.abort();
    });
}

#[test]
fn a_zone_takes_only_a_token_for_itself_and_never_shows_it() {
    with_route(async |f| {
        f.world.inner().tokens.insert(
            "broad-token".into(),
            vec![
                ("example.com".into(), "zone1".into()),
                ("example.org".into(), "zone2".into()),
            ],
        );
        for (token, code) in [
            ("broad-token", "acme.token_scope"),
            ("two words", "validation.failed"),
        ] {
            let body = json!({"provider": "cloudflare", "token": token});
            assert_eq!(f.refused(Method::PUT, ZONE, body).await, code);
        }
        let body = json!({"provider": "cloudflare", "token": ["nested-secret"]});
        let (status, reply) = call(&f.state, Method::PUT, ZONE, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(!reply.to_string().contains("nested-secret"), "{reply}");
        let body = json!({"provider": "cloudflare", "token": "unknown-token"});
        let (status, reply) = call(&f.state, Method::PUT, ZONE, Some(body)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(reply["error"]["code"], "acme.provider_failed");
        assert!(!reply.to_string().contains("unknown-token"), "{reply}");

        let list = async || {
            call(&f.state, Method::GET, "/api/v1/acme/zones", None)
                .await
                .1
        };
        assert_eq!(list().await["data"], json!([]));
        f.authorize().await;
        let listed = list().await;
        assert_eq!(listed["data"][0]["provider"], "cloudflare");
        assert!(!listed.to_string().contains(TOKEN), "{listed}");
        let (status, _) = call(&f.state, Method::DELETE, ZONE, None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _) = call(&f.state, Method::DELETE, ZONE, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    });
}

#[laravel::test(app = crate::app::testing)]
async fn the_timer_renews_with_a_third_left_and_follows_the_answering_node(
    _app: laravel::Application,
) {
    let now = Utc::now();
    let stored = |left: i64, served_by: Option<&str>, retry: Option<i64>| {
        let key = db::encrypt("K".to_owned());
        let served_by = served_by.map(str::to_owned);
        async move {
            Stored {
                route_id: 1,
                hostname: "tool.example.com".into(),
                enabled: true,
                chain: "C".into(),
                key: key.await.unwrap(),
                leaf_sha256: "L".into(),
                not_before: now - TimeDelta::days(90 - left),
                not_after: now + TimeDelta::days(left),
                served_by,
                error_code: None,
                retry_at: retry.map(|hours| now + TimeDelta::hours(hours)),
            }
        }
    };
    let up = |_: &str| true;
    let edge = Some("edge");
    let fresh = stored(80, edge, None).await;
    assert_eq!(
        due(&fresh, edge, now, up),
        Due::At(now + TimeDelta::days(50))
    );
    assert_eq!(due(&stored(30, edge, None).await, edge, now, up), Due::Now);
    // Another node answers clients now, or nobody proved it yet.
    assert_eq!(due(&fresh, Some("router"), now, up), Due::Now);
    assert_eq!(due(&stored(80, None, None).await, edge, now, up), Due::Now);
    // A failed attempt waits, an offline node is waited for, and a Cluster change goes first.
    assert_eq!(
        due(&stored(20, edge, Some(6)).await, edge, now, up),
        Due::At(now + TimeDelta::hours(6))
    );
    assert_eq!(
        due(&stored(20, edge, None).await, edge, now, |_| false),
        Due::WhenOnline("edge".into())
    );
    assert_eq!(due(&fresh, None, now, up), Due::At(now + BUSY));
}
