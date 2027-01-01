use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::{Method, StatusCode};
use laravel::Application;
use orbit_hub_core::acme::fake::World;
use orbit_hub_core::presence::ConnId;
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
    /// Clients go on getting this, whatever Caddy took.
    stuck: Option<Option<String>>,
    /// The connection ends with the next configuration: Caddy applies it, and nobody hears of it or of a later order.
    drops: bool,
    gone: bool,
    /// The networks whose visitors each site answers, where it names any.
    clients: BTreeMap<String, Value>,
}

impl Node {
    fn answer(&mut self, kind: &str, params: &Value) -> Result<Value, ActionError> {
        if self.gone {
            return Err(ActionError::coded("node.unreachable", "synthetic loss"));
        }
        match kind {
            action::ROUTE_CADDY_CONVERGE => {
                let sites = params["sites"].as_array().unwrap();
                let named = sites.iter().filter(|site| !site["clients"].is_null());
                self.clients = named
                    .map(|site| {
                        (
                            site["domain"].as_str().unwrap().to_owned(),
                            site["clients"].clone(),
                        )
                    })
                    .collect();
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
                if std::mem::take(&mut self.drops) {
                    self.gone = true;
                    return Err(ActionError::coded("node.unreachable", "synthetic loss"));
                }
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
                    let presents = self.stuck.clone().unwrap_or(presents);
                    let proved = match probe.trust {
                        Trust::Public => {
                            probe.leaf_sha256.is_some() && probe.leaf_sha256 == presents
                        }
                        Trust::Fleet => presents.is_none(),
                    };
                    if !proved {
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
        stored.unwrap().public.unwrap().leaf_sha256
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
            "SELECT private_key FROM issued_certificates",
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
        f.node().stuck = Some(None);
        assert_eq!(
            f.set("lets_encrypt").await["error_code"],
            "route.probe_failed"
        );
        f.node().stuck = None;
        assert_eq!(f.presents(), None);
        assert_eq!(f.shown().await["certificate"], Value::Null);
        assert_operations_hold_none_of(&[TOKEN, "PRIVATE KEY"]).await;

        // The certificate of the first of these attempts is not lost.
        let done = f.set("lets_encrypt").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(f.world.inner().issued, 1);

        // Giving it back can fail as well, and then clients go on getting it.
        let now = f.presents();
        f.node().stuck = Some(now);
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
    db::sql("UPDATE issued_certificates SET not_before = ?2, not_after = ?3 WHERE leaf_sha256 = (SELECT leaf_sha256 FROM route_certificates WHERE route_id = ?1)")
        .unwrap()
        .bind(f.route)
        .bind(db::ts(now - TimeDelta::days(90 - days)))
        .bind(db::ts(now + TimeDelta::days(days)))
        .update()
        .await
        .unwrap();
    db::sql("UPDATE route_certificates SET retry_at = NULL WHERE route_id = ?1")
        .unwrap()
        .bind(f.route)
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
        let now = f.presents();
        f.node().stuck = Some(now);
        age(&f, 28).await;
        let shown = until(&f, |shown| shown["error_code"] == "route.probe_failed").await;
        assert_eq!(shown["served_by"], "edge");
        assert_eq!(f.leaf().await, first);
        assert_eq!(f.presents().as_deref(), Some(&*first));
        assert_eq!(f.world.inner().issued, 2);
        let kept = certificates::issued(f.route).await.unwrap();
        assert_eq!(
            kept.len(),
            2,
            "the renewal is kept beside the one that serves"
        );
        assert_eq!(kept[1].leaf_sha256, first);
        f.node().stuck = None;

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
        assert_eq!(second, kept[0].leaf_sha256);
        assert_eq!(f.presents(), Some(second));
        // The one that failed to get there is the one that did: nobody ordered a third.
        assert_eq!(f.world.inner().issued, 2);
        assert_eq!(certificates::issued(f.route).await.unwrap().len(), 1);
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
    let key = db::encrypt("K".to_owned()).await.unwrap();
    let stored = |left: i64, served_by: Option<&str>, retry: Option<i64>| Stored {
        route_id: 1,
        public: Some(Certificate {
            leaf_sha256: "L".into(),
            hostname: DOMAIN.into(),
            chain: "C".into(),
            key: key.clone(),
            not_before: now - TimeDelta::days(90 - left),
            not_after: now + TimeDelta::days(left),
        }),
        served_by: served_by.map(str::to_owned),
        retry_at: retry.map(|hours| now + TimeDelta::hours(hours)),
    };
    let edge = Some("edge");
    let at = |node: &str| Answering::Node(node.to_owned());
    let connection = |id| Connection::Nats(ConnId::new("test", id));
    let (one, two) = (connection(1), connection(2));
    let ask = |stored: &Stored, node: &str| due(stored, &at(node), now, Some(&one), Some(&one));
    let fresh = stored(80, edge, None);
    assert_eq!(ask(&fresh, "edge"), Due::At(now + TimeDelta::days(50)));
    assert_eq!(ask(&stored(30, edge, None), "edge"), Due::Now);
    // Another node answers clients now, or nobody proved it yet.
    assert_eq!(ask(&fresh, "router"), Due::Now);
    assert_eq!(ask(&stored(80, None, None), "edge"), Due::Now);
    // A failed attempt waits, a node without a connection is waited for, and a Cluster change goes first.
    let (failed, unproved) = (stored(20, edge, Some(6)), stored(80, None, Some(6)));
    let later = Due::At(now + TimeDelta::hours(6));
    assert_eq!(ask(&failed, "edge"), later);
    assert_eq!(ask(&unproved, "edge"), later);
    for stored in [&failed, &unproved] {
        let waits = due(stored, &at("edge"), now, None, Some(&one));
        assert_eq!(waits, Due::WhenOnline);
    }
    for unknown in [Answering::Changing, Answering::Nobody] {
        let busy = due(&fresh, &unknown, now, Some(&one), None);
        assert_eq!(busy, Due::At(now + SOON));
    }
    // A node that is there over another connection proves at once. The authority is not asked sooner for that.
    assert_eq!(
        due(&unproved, &at("edge"), now, Some(&two), Some(&one)),
        Due::Now
    );
    assert_eq!(
        due(&failed, &at("edge"), now, Some(&two), Some(&one)),
        later
    );
    // The way back to the node's own authority is followed until it is proved, and no longer.
    let own = |served_by| Stored {
        public: None,
        ..stored(80, served_by, None)
    };
    assert_eq!(ask(&own(None), "edge"), Due::Now);
    assert_eq!(ask(&own(edge), "edge"), Due::Never);
    assert_eq!(ask(&own(edge), "router"), Due::Never);
}

/// An ingress answers the whole internet on its web ports, and a trusted certificate makes a private name there look public.
#[test]
fn a_public_certificate_keeps_everyone_outside_wireguard_out() {
    with_route(async |f| {
        f.authorize().await;
        assert_eq!(f.set("lets_encrypt").await["status"], "succeeded");
        let wireguard = crate::access::WireGuardNetwork::configured().cidr();
        let only = BTreeMap::from([(DOMAIN.to_owned(), json!([wireguard]))]);
        assert_eq!(f.node().clients, only);
        // Another converge of the node keeps it, and no other Route gets such a rule.
        let body = json!({"node": "edge"});
        let (_, reply) = call(
            &f.state,
            Method::POST,
            "/api/v1/routes/converge",
            Some(body),
        )
        .await;
        let done = finished(&f.state, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(f.node().clients, only);
        assert_eq!(f.set("orbit").await["status"], "succeeded");
        assert_eq!(f.node().clients, BTreeMap::new());
    });
}

#[test]
fn a_reset_is_refused_for_a_route_that_can_have_no_public_certificate() {
    with_route(async |f| {
        let open = proxy("www.example.com", "public").await;
        let instance =
            orbit_hub_test_support::instance_on("edge", "shop", "laravel-app", "active").await;
        let new = rdb::NewRoute {
            domain: "shop.orbit".into(),
            publication: "private".into(),
            node: "edge".into(),
            instance_id: Some(instance),
            web_root: None,
            upstream: None,
        };
        let app = rdb::insert(&new, Utc::now()).await.unwrap().unwrap();
        rdb::set_status(app, "active", Utc::now()).await.unwrap();
        let before = crate::api::tests::operation_count().await;
        for route in [open, app] {
            for issuer in ["orbit", "lets_encrypt"] {
                let path = format!("/api/v1/routes/{route}/certificate");
                let code = f
                    .refused(Method::PUT, &path, json!({"issuer": issuer}))
                    .await;
                assert_eq!(code, UNSUPPORTED, "{route} {issuer}");
            }
        }
        assert_eq!(crate::api::tests::operation_count().await, before);
        assert!(f.agent.runs().is_empty());
        // A private proxy takes a reset at any time and without a zone, and its node proves it.
        let done = f.set("orbit").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(f.orders(action::CLUSTER_ROUTER_PROBE) > 0);
        assert_eq!(f.presents(), None);
    });
}

/// Loses the connection in the middle of `issuer`, right after the node's Caddy applied it, and waits until the Hub gave up over
/// that one. Answers what the Route showed.
async fn lose_during(f: &Fixture, issuer: &str) -> Value {
    f.node().drops = true;
    assert_eq!(f.set(issuer).await["status"], "failed");
    let shown = until(f, |shown| !shown["retry_at"].is_null()).await;
    assert_eq!(shown["served_by"], Value::Null, "{shown}");
    shown
}

/// Brings the node back over another connection. With `noticed` it was offline for the Hub. Otherwise it is back within the grace
/// of a disconnect, and was online all along.
async fn reconnect(f: &Fixture, noticed: bool) {
    let (before, after) = (ConnId::new("test", 1), ConnId::new("test", 2));
    if noticed {
        crate::presence::test_go_offline(&f.state, "edge", Utc::now()).await;
    } else {
        crate::presence::test_disconnect(&f.state, "edge", &before);
    }
    f.node().gone = false;
    crate::presence::test_connect(&f.state, "edge", after, Utc::now()).await;
}

/// Waits until the node presents `leaf`.
async fn presented(f: &Fixture, leaf: Option<&str>) {
    for _ in 0..200 {
        if f.presents().as_deref() == leaf {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the node presents {:?}, not {leaf:?}", f.presents());
}

#[test]
fn a_connection_lost_during_a_reset_is_made_good_when_the_node_is_back() {
    for noticed in [true, false] {
        with_route(async |f| {
            f.authorize().await;
            assert_eq!(f.set("lets_encrypt").await["status"], "succeeded");
            let leaf = f.leaf().await;
            let timer = laravel::task::spawn(run((*f.state).clone()));
            // Caddy took the reset, and the way back never arrived. The Hub does not claim otherwise meanwhile.
            let between = lose_during(&f, "orbit").await;
            assert_eq!(between["issuer"], "lets_encrypt");
            assert_eq!(f.presents(), None);
            reconnect(&f, noticed).await;
            presented(&f, Some(&leaf)).await;
            let shown = until(&f, |shown| shown["served_by"] == "edge").await;
            assert_eq!(shown["error_code"], Value::Null);
            assert_eq!(f.world.inner().issued, 1);
            timer.abort();
        });
    }
}

/// The same for a Route that never had a public certificate: what a reset began is finished, and nothing is ordered for it.
#[test]
fn a_connection_lost_during_the_first_reset_is_made_good_too() {
    for noticed in [true, false] {
        with_route(async |f| {
            let timer = laravel::task::spawn(run((*f.state).clone()));
            let between = lose_during(&f, "orbit").await;
            assert_eq!(between["issuer"], "orbit");
            reconnect(&f, noticed).await;
            assert_eq!(until(&f, Value::is_null).await, Value::Null);
            assert_eq!(f.presents(), None);
            assert_eq!(f.world.inner().accounts, 0);
            timer.abort();
        });
    }
}

#[test]
fn a_connection_lost_during_an_activation_leaves_no_public_certificate_behind() {
    for noticed in [true, false] {
        with_route(async |f| {
            f.authorize().await;
            let timer = laravel::task::spawn(run((*f.state).clone()));
            // The Route is on its node's own certificate by the records, and nobody proved that yet.
            let between = lose_during(&f, "lets_encrypt").await;
            assert_eq!(between["issuer"], "orbit", "{between}");
            assert!(f.presents().is_some());
            reconnect(&f, noticed).await;
            presented(&f, None).await;
            assert_eq!(until(&f, Value::is_null).await, Value::Null);
            timer.abort();
        });
    }
}

/// The CA of a node is from before the Route and permits no name outside the fleet's suffix. Without a new one, no client would
/// accept what the node presents after a reset.
#[test]
fn a_reset_has_the_node_ca_cover_the_name_first() {
    with_route(async |f| {
        orbit_hub_core::pki::generate(true).await.unwrap();
        db::sql("UPDATE routes SET status = 'pending' WHERE id = ?1")
            .unwrap()
            .bind(f.route)
            .update()
            .await
            .unwrap();
        orbit_hub_core::pki::for_node("edge", "orbit")
            .await
            .unwrap();
        rdb::set_status(f.route, "active", Utc::now())
            .await
            .unwrap();
        let names = async || db::pki::intermediate("edge").await.unwrap().unwrap().domain;
        assert_eq!(names().await, "orbit");
        f.authorize().await;
        assert_eq!(f.set("lets_encrypt").await["status"], "succeeded");
        assert_eq!(names().await, "orbit");

        let before = f.agent.runs().len();
        assert_eq!(f.set("orbit").await["status"], "succeeded");
        assert_eq!(names().await, format!("orbit,{DOMAIN}"));
        let runs = f.agent.runs().split_off(before);
        let kinds: Vec<_> = runs.iter().map(|run| &*run.kind).collect();
        assert_eq!(
            kinds,
            [
                action::PKI_RENEW,
                action::ROUTE_CADDY_CONVERGE,
                action::CLUSTER_ROUTER_PROBE
            ]
        );
        // The next reset finds it covered.
        let before = f.agent.runs().len();
        assert_eq!(f.set("orbit").await["status"], "succeeded");
        assert!(
            f.agent.runs()[before..]
                .iter()
                .all(|run| run.kind != action::PKI_RENEW)
        );
        assert_operations_hold_none_of(&["PRIVATE KEY"]).await;
    });
}
