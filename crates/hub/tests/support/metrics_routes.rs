//! The read of the requests to Routes: which Routes a reader gets, where the Hub says that their visitors arrive, and what is left when
//! the Metrics node has no answer.

use orbit_proto::dashboard::{
    Change as Difference, Compared, Count, Period,
    routes::{DomainRequests, Domains, MAX_DOMAINS, Query, Reply},
};

use super::*;

const PATH: &str = "/api/v1/insights/routes";
const KIND: &str = rpc::kind::METRICS_ROUTES;
/// The reader, who runs nothing.
const READER: &str = "reader";
const READER_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 20);

/// Whether the agent of [`testing_routes`] knows the question.
struct Knows(Arc<AtomicBool>);

/// An agent that counted as many requests for each Route as its ID, or one from before the question.
fn testing_routes() -> Application {
    let knows = Arc::new(AtomicBool::new(true));
    let known = Arc::clone(&knows);
    let builder = crate::app::testing_builder(move |state| {
        let known = Arc::clone(&known);
        let agent = Agent::new(move |kind, params| {
            if kind != KIND {
                return Ok(json!({}));
            }
            if !known.load(Ordering::Relaxed) {
                let refused = "no call metrics.routes synthetic-hunter2";
                return Err(orbit_proto::ActionError::coded("rpc.unknown", refused));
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

async fn place_metrics() {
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

async fn grant(node: &str) {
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

/// A reader gets exactly the Routes that it may read, in the sums, in the list and in whether there are more, and the node is asked about
/// no other. Each Route goes along with the machines that its visitors reach, the first one first.
#[laravel::test(app = testing_routes)]
async fn a_reader_gets_the_requests_to_the_routes_that_it_reaches(app: Application) {
    use orbit_hub_test_support::instance_on;

    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(12, "edge"), (13, "router"), (14, "app"), (15, "worker")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    let now = Utc::now();
    let fields = db::clusters::Fields {
        name: "shop".into(),
        tld: Some("shop.test".into()),
    };
    let cluster = db::clusters::insert(&fields, now).await.unwrap();
    for node in ["router", "app"] {
        db::clusters::add_member(cluster, node, now).await.unwrap();
    }
    let routing = async |mode: &str| {
        db::sql(
            "UPDATE clusters SET state = 'active', router_status = 'active', routing_mode = ?2,
                 router = (SELECT id FROM nodes WHERE name = 'router') WHERE id = ?1",
        )
        .unwrap()
        .bind(cluster)
        .bind(mode)
        .statement()
        .await
        .unwrap();
    };
    routing("router").await;

    let active = db::instances::status::ACTIVE;
    let on = async |slug| instance_on("app", slug, "laravel-app", active).await;
    let (production, feature, split) = (on("live").await, on("feature").await, on("split").await);
    db::sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = 'worker') WHERE id = ?1")
        .unwrap()
        .bind(split)
        .statement()
        .await
        .unwrap();
    let live = Some("https://live.prod");
    let front = add_route("shop.example", "public", "edge", None, live).await;
    let behind = add_route("live.prod", "private", "app", Some(production), None).await;
    let private = add_route("feature-a.shop.test", "private", "app", Some(feature), None).await;
    let parted = add_route("split.shop.test", "private", "app", Some(split), None).await;
    let tool = Some("http://127.0.0.1:3000");
    let own = add_route("tool.test", "private", READER, None, tool).await;
    let near = add_route("status.shop.test", "private", "router", None, tool).await;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let show = async |ip: Ipv4Addr| {
        let response = app.get(format!("{PATH}?period=24h")).with_ip(ip).await;
        response.assert_ok();
        let shown = response.json()["data"].clone();
        crate::api::insights::tests::assert_fits("InsightsRoutes", &shown);
        let asked = agent.runs().pop().unwrap();
        assert_eq!((&*asked.kind, &*asked.node), (KIND, NODE));
        let query: Query = serde_json::from_value(asked.params).unwrap();
        (shown, query)
    };
    let places = |query: &Query| -> Vec<(i64, Vec<String>)> {
        let routes = query.routes.iter();
        routes.map(|one| (one.id, one.places.clone())).collect()
    };
    let at = |names: &[&str]| {
        names
            .iter()
            .map(|&name| name.to_owned())
            .collect::<Vec<_>>()
    };

    // Everything, but for the private name whose requests the public Route in front of it has.
    let (all, asked) = show(SERVING_IP).await;
    let expected = [
        (front, at(&["edge"])),
        (private, at(&["router", "app"])),
        (parted, at(&["router", "app"])),
        (own, at(&[READER])),
        (near, at(&["router"])),
    ];
    assert_eq!(places(&asked), expected);
    assert_eq!(all["scope"], "fleet");
    let sum = (front + private + parted + own + near) as f64;
    assert_eq!(all["series"][0]["metric"], "requests");
    assert_eq!(all["series"][0]["group"], "total");
    assert_eq!(all["series"][0]["current"]["value"], sum);
    assert_eq!(all["series"][1]["group"], "failed");
    assert_eq!(all["series"][1]["current"]["values"], json!(vec![0.0; 24]));
    assert_eq!(all["sources"]["metrics"]["status"], "available");
    assert_eq!(listed(&all)[0], (front, "shop.example".to_owned()));
    assert_eq!(
        all["domains"]["found"][0]["requests"]["current"],
        json!({"value": front as f64, "coverage": "complete", "reasons": []})
    );
    // What a Route counts from is when it was added.
    let record = db::routes::get(front).await.unwrap().unwrap();
    assert_eq!(asked.routes[0].since, record.created_at);

    // A node with a grant to one node gets what it can read there, and its own. It does not reach the Route in front of `live.prod`,
    // so it gets that one, and nothing tells it that there is another. An Instance with a worker elsewhere needs a grant to both.
    grant("app").await;
    let (shown, asked) = show(READER_IP).await;
    let reached = [
        (behind, "live.prod"),
        (private, "feature-a.shop.test"),
        (own, "tool.test"),
    ];
    let reached = reached.map(|(id, name)| (id, name.to_owned()));
    assert_eq!(listed(&shown), reached);
    assert_eq!(asked.routes.len(), 3);
    assert_eq!(shown["scope"], "granted");
    assert_eq!(shown["domains"]["more"], false);
    assert_eq!(
        shown["series"][0]["current"]["value"],
        (behind + private + own) as f64
    );
    for hidden in ["shop.example", "split.", "status.", "edge", "router"] {
        assert!(!shown.to_string().contains(hidden), "{hidden}: {shown}");
    }
    grant("worker").await;
    grant("edge").await;
    let (shown, _) = show(READER_IP).await;
    let ids: Vec<_> = listed(&shown).into_iter().map(|(id, _)| id).collect();
    assert_eq!(ids, [front, private, parted, own]);

    // Without the Router, a visitor goes to the Route's own node.
    routing("direct").await;
    let (_, asked) = show(READER_IP).await;
    assert!(places(&asked).contains(&(private, at(&["app"]))));

    // Being the node of an Instance is no grant to read it.
    db::access::add_grant("app", NODE, now).await.unwrap();
    let (shown, asked) = show(Ipv4Addr::new(10, 44, 0, 14)).await;
    assert_eq!((listed(&shown), asked.routes.len()), (Vec::new(), 0));
    assert_eq!(shown["series"], json!([]));
    let nothing = json!({"found": [], "more": false, "reasons": []});
    assert_eq!(shown["domains"], nothing);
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
