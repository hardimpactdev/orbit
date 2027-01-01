//! The read of the requests to Routes: which Routes a reader gets, by an ID that no other Route ever has, and what is left when the
//! Metrics node has no answer.

use orbit_proto::dashboard::{
    Change as Difference, Compared, Count, Period,
    routes::{DomainRequests, Domains, MAX_DOMAINS, Query, Reply},
};

use super::*;

const PATH: &str = "/api/v1/insights/routes";
const KIND: &str = rpc::kind::METRICS_ROUTES;
/// The reader, who runs nothing.
pub(super) const READER: &str = "reader";
pub(super) const READER_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 20);

/// Whether the agent of [`testing_routes`] knows the question.
pub(super) struct Knows(pub(super) Arc<AtomicBool>);

/// An agent that counted as many requests for each Route as its ID, or one from before the question.
pub(super) fn testing_routes() -> Application {
    let knows = Arc::new(AtomicBool::new(true));
    let known = Arc::clone(&knows);
    let builder = crate::app::testing_builder(move |state| {
        let known = Arc::clone(&known);
        let agent = Agent::new(move |kind, params| {
            let (runs, processes) = (rpc::kind::METRICS_RUNS, rpc::kind::METRICS_PROCESSES);
            let databases = rpc::kind::METRICS_DATABASES;
            if ![KIND, runs, processes, databases].contains(&kind) {
                return Ok(json!({}));
            }
            if !known.load(Ordering::Relaxed) {
                let refused = "no such call synthetic-hunter2";
                return Err(orbit_proto::ActionError::coded("rpc.unknown", refused));
            }
            if kind == runs {
                return Ok(super::runs::told(params));
            }
            if kind == processes {
                return Ok(super::processes::told(params));
            }
            if kind == databases {
                return Ok(super::databases::told(params));
            }
            let query: Query = serde_json::from_value(params.clone()).unwrap();
            Ok(serde_json::to_value(told(&query)).unwrap())
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });
    crate::app::testing_mcp_from(builder.with_services(move |services| {
        services.instance(Knows(Arc::clone(&knows)));
    }))
}

fn told(query: &Query) -> Reply {
    let both = |value: f64| Compared {
        current: whole(value),
        previous: whole(1.0),
        change: Difference::between(&whole(1.0), &whole(value)),
    };
    let found = query.routes.iter().take(MAX_DOMAINS);
    let found = found.map(|route| DomainRequests {
        id: route.id,
        requests: both(route.id as f64),
        failed: both(0.0),
    });
    let domains = Domains {
        found: found.collect(),
        more: query.routes.len() > MAX_DOMAINS,
        reasons: BTreeSet::new(),
    };
    let all: i64 = query.routes.iter().map(|route| route.id).sum();
    let scraped = "2026-12-30T10:41:31Z".parse().unwrap();
    Reply::build(query, Some(scraped), domains, |group, _| -> Count {
        whole(if group == "total" { all as f64 } else { 0.0 })
    })
}

pub(super) async fn place_metrics() {
    db::sql(
        "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
         VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'synthetic', 'ready')",
    )
    .unwrap()
    .bind(NODE)
    .statement()
    .await
    .unwrap();
}

/// Adds an active Route and returns its ID.
async fn add_route(
    domain: &str,
    publication: &str,
    node: &str,
    instance: Option<i64>,
    upstream: Option<&str>,
) -> i64 {
    let now = Utc::now();
    let route = db::routes::NewRoute {
        domain: domain.into(),
        publication: publication.into(),
        node: node.into(),
        instance_id: instance,
        web_root: None,
        upstream: upstream.map(str::to_owned),
    };
    let id = db::routes::insert(&route, now).await.unwrap().unwrap();
    db::routes::set_status(id, "active", now).await.unwrap();
    id
}

pub(super) async fn grant(node: &str) {
    let granted = db::access::add_grant(READER, node, Utc::now()).await;
    assert!(granted.unwrap(), "{node}");
}

/// The IDs and the names of the domains in an answer.
fn listed(shown: &Value) -> Vec<(i64, String)> {
    let found = shown["domains"]["found"].as_array().unwrap().iter();
    let named = found.map(|one| {
        assert_eq!(one["ref"]["type"], "route");
        let id = one["ref"]["id"].as_i64().unwrap();
        (id, one["name"].as_str().unwrap().to_owned())
    });
    named.collect()
}

async fn expect_routes(app: &Application, ip: Ipv4Addr, expected: &[(i64, &str)]) -> Value {
    let response = app.get(format!("{PATH}?period=24h")).with_ip(ip).await;
    response.assert_ok();
    let shown = response.json()["data"].clone();
    crate::api::insights::tests::assert_fits("InsightsRoutes", &shown);
    let named: Vec<_> = expected
        .iter()
        .map(|(id, name)| (*id, (*name).to_owned()))
        .collect();
    assert_eq!(listed(&shown), named);
    // The node is asked about these and no other, by what never changes.
    let asked = state(app).await.bus.agent().unwrap().runs().pop().unwrap();
    assert_eq!((&*asked.kind, &*asked.node), (KIND, NODE));
    let query: Query = serde_json::from_value(asked.params.clone()).unwrap();
    let ids = query.routes.iter().map(|route| route.id);
    assert!(ids.eq(expected.iter().map(|(id, _)| *id)));
    for (_, name) in expected {
        assert!(!asked.params.to_string().contains(name), "{name}");
    }
    shown
}

/// A reader gets exactly the Routes that it may read, in the sums, in the list and in whether there are more. One that forwards to
/// another is there beside that, each with its own numbers.
#[laravel::test(app = testing_routes)]
async fn a_reader_gets_the_requests_to_the_routes_that_it_reaches(app: Application) {
    use orbit_hub_test_support::instance_on;

    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(12, "edge"), (14, "app"), (15, "worker")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    let active = db::instances::status::ACTIVE;
    let on = async |slug| instance_on("app", slug, "laravel-app", active).await;
    let (production, split) = (on("live").await, on("split").await);
    db::sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = 'worker') WHERE id = ?1")
        .unwrap()
        .bind(split)
        .statement()
        .await
        .unwrap();
    let live = Some("https://live.prod");
    let front = add_route("shop.example", "public", "edge", None, live).await;
    let behind = add_route("live.prod", "private", "app", Some(production), None).await;
    let parted = add_route("split.shop.test", "private", "app", Some(split), None).await;
    let tool = Some("http://127.0.0.1:3000");
    let own = add_route("tool.test", "private", READER, None, tool).await;
    let (front, behind) = ((front, "shop.example"), (behind, "live.prod"));
    let (parted, own) = ((parted, "split.shop.test"), (own, "tool.test"));

    let all = expect_routes(&app, SERVING_IP, &[front, behind, parted, own]).await;
    assert_eq!(all["scope"], "fleet");
    let sum = (front.0 + behind.0 + parted.0 + own.0) as f64;
    assert_eq!(all["series"][0]["metric"], "requests");
    assert_eq!(all["series"][0]["group"], "total");
    assert_eq!(all["series"][0]["current"]["value"], sum);
    assert_eq!(all["series"][1]["group"], "failed");
    assert_eq!(all["series"][1]["current"]["values"], json!(vec![0.0; 24]));
    assert_eq!(all["sources"]["metrics"]["status"], "available");
    assert_eq!(
        all["domains"]["found"][0]["requests"]["current"],
        json!({"value": front.0 as f64, "coverage": "complete", "reasons": []})
    );

    // With a grant to one node a reader gets what it can read there, and its own. An Instance with a worker elsewhere needs a grant to
    // both, and nothing says that there is more.
    grant("app").await;
    let shown = expect_routes(&app, READER_IP, &[behind, own]).await;
    assert_eq!(shown["scope"], "granted");
    assert_eq!(shown["domains"]["more"], false);
    assert_eq!(
        shown["series"][0]["current"]["value"],
        (behind.0 + own.0) as f64
    );
    for hidden in ["shop.example", "split", "edge"] {
        assert!(!shown.to_string().contains(hidden), "{hidden}: {shown}");
    }
    grant("worker").await;
    grant("edge").await;
    expect_routes(&app, READER_IP, &[front, behind, parted, own]).await;

    // Being the node of an Instance is no grant to read it.
    let granted = db::access::add_grant("app", NODE, Utc::now()).await;
    assert!(granted.unwrap());
    let shown = expect_routes(&app, Ipv4Addr::new(10, 44, 0, 14), &[]).await;
    assert_eq!(shown["series"], json!([]));
    let nothing = json!({"found": [], "more": false, "reasons": []});
    assert_eq!(shown["domains"], nothing);
}

/// A Route that takes the domain of another one stays itself, and one that is added later never gets the ID of one that is gone. So
/// its reader is told nothing of what the domain had before (F1).
#[laravel::test(app = testing_routes)]
async fn a_domain_that_another_route_had_brings_none_of_its_requests(app: Application) {
    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(12, "edge"), (14, "app")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    grant("app").await;
    let tool = Some("http://127.0.0.1:3000");
    let now = Utc::now();
    let mine = add_route("mine.test", "private", "app", None, tool).await;
    let theirs = add_route("name.test", "private", "edge", None, tool).await;
    db::routes::delete(theirs).await.unwrap();
    let mut route = db::routes::get(mine).await.unwrap().unwrap();
    route.domain = "name.test".into();
    assert!(db::routes::update(&route, now).await.unwrap());
    let shown = expect_routes(&app, READER_IP, &[(mine, "name.test")]).await;
    assert_eq!(shown["series"][0]["current"]["value"], mine as f64);

    let next = add_route("next.test", "private", "app", None, tool).await;
    assert!(next > theirs, "the ID {theirs} was another Route's");
    // Also when the one that is gone was the last of all.
    db::routes::delete(next).await.unwrap();
    let again = add_route("next.test", "private", "app", None, tool).await;
    assert!(again > next);
    let expected = [(mine, "name.test"), (again, "next.test")];
    expect_routes(&app, READER_IP, &expected).await;
}

/// The list is cut after it was decided what the reader reaches, so others neither fill it nor make it say that there are more.
#[laravel::test(app = testing_routes)]
async fn more_domains_are_only_ever_those_of_the_reader(app: Application) {
    seed_metrics_node(&app).await;
    place_metrics().await;
    seed_node(&app, "edge", Ipv4Addr::new(10, 44, 0, 12)).await;
    seed_node(&app, READER, READER_IP).await;
    grant("edge").await;
    let tool = Some("http://127.0.0.1:3000");
    for at in 0..50 {
        add_route(&format!("other-{at}.test"), "private", NODE, None, tool).await;
    }
    let mut own = Vec::new();
    for at in 0..50 {
        own.push(add_route(&format!("own-{at}.test"), "private", "edge", None, tool).await);
    }
    let show = async |ip: Ipv4Addr| {
        let response = app.get(format!("{PATH}?period=7d")).with_ip(ip).await;
        response.assert_ok();
        response.json()["data"].clone()
    };
    let shown = show(READER_IP).await;
    let ids: Vec<_> = listed(&shown).into_iter().map(|(id, _)| id).collect();
    assert_eq!((ids, &shown["domains"]["more"]), (own, &json!(false)));
    assert!(!shown.to_string().contains("other-"));
    let shown = show(SERVING_IP).await;
    assert_eq!(listed(&shown).len(), 50);
    assert_eq!(shown["domains"]["more"], true);
    add_route("own-50.test", "private", "edge", None, tool).await;
    assert_eq!(show(READER_IP).await["domains"]["more"], true);
}

/// Without an answer of the Metrics node the read is there, says why, and has a gap for each number. So it is when that node's agent is
/// older than the question.
#[laravel::test(app = testing_routes)]
async fn the_requests_to_routes_are_unavailable_while_the_agent_does_not_know_them(
    app: Application,
) {
    let gap = |reason: &str| json!({"metrics": {"status": "unavailable", "reason": reason, "observed_at": null}});
    let show = async |period: &str| {
        let response = app.get(format!("{PATH}?period={period}")).await;
        response.assert_ok();
        let shown = response.json()["data"].clone();
        crate::api::insights::tests::assert_fits("InsightsRoutes", &shown);
        shown
    };
    seed_node(&app, NODE, NODE_IP).await;
    let tool = Some("http://127.0.0.1:3000");
    let id = add_route("tool.test", "private", NODE, None, tool).await;
    assert_eq!(show("24h").await["sources"], gap("disabled"));
    let enable = app.post("/api/v1/extensions/metrics/enable").await;
    enable.assert_ok();
    assert_eq!(show("24h").await["sources"], gap("not_configured"));
    place_metrics().await;

    let knows = app.resolve::<Knows>().await;
    knows.0.store(false, Ordering::Relaxed);
    for (period, buckets) in [("24h", 24), ("7d", 56), ("30d", 30)] {
        let shown = show(period).await;
        assert_eq!(shown["sources"], gap("unavailable"));
        for series in shown["series"].as_array().unwrap() {
            for window in [&series["current"], &series["previous"]] {
                assert_eq!(window["values"], json!(vec![Value::Null; buckets]));
                assert_eq!(window["value"], Value::Null);
                assert_eq!(window["reasons"], json!(["unavailable"]));
            }
        }
        let unread = json!({"found": [], "more": false, "reasons": ["unavailable"]});
        assert_eq!(shown["domains"], unread);
        assert!(!shown.to_string().contains("hunter2"), "{shown}");
    }
    // Once the agent is updated the same read has the numbers.
    knows.0.store(true, Ordering::Relaxed);
    assert_eq!(listed(&show("24h").await), [(id, "tool.test".to_owned())]);

    // One that answers too late is as late.
    let state = state(&app).await;
    let agent = Arc::clone(state.bus.agent().unwrap());
    let slow = Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent);
    let late = AppState {
        bus: Arc::new(slow.with_call_delay(Duration::from_mins(1))),
        ..(*state).clone()
    };
    let github = (*app.resolve::<orbit_github_api::GitHubApi>().await).clone();
    let host = crate::extension_host::host(Arc::new(late), github);
    let caller = crate::access::caller(SERVING_IP.into()).await;
    let caller = caller.unwrap().unwrap();
    let read = crate::api::insights::routes::read(&state, &host, &caller, Period::Day, Utc::now());
    let shown = serde_json::to_value(read.await.unwrap()).unwrap();
    assert_eq!(shown["sources"], gap("timed_out"));
    assert_eq!(shown["domains"]["reasons"], json!(["timed_out"]));

    for query in ["", "?period=1h", "?period=24h&domain=tool.test"] {
        let response = app.get(format!("{PATH}{query}")).await;
        response.assert_status(422);
    }
    let over_mcp = tool_answer(&app).await;
    assert_eq!(over_mcp["data"]["buckets"], 30);
    assert_eq!(listed(&over_mcp["data"]), [(id, "tool.test".to_owned())]);
    seed_node(&app, READER, READER_IP).await;
    let refused = app
        .get("/api/v1/insights/routes?period=24h")
        .with_ip(READER_IP)
        .await;
    refused.assert_status(403);
}

async fn tool_answer(app: &Application) -> Value {
    tool(app, "insights-routes", json!({"period": "30d"})).await
}
