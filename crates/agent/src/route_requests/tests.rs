use orbit_caddy::live_test_support::{Live, answer, backend, dev};
use serde_json::{Value, json};

use super::*;

const NOW: i64 = 1_798_600_000;

/// What Caddy has counted since it loaded its configuration at `loaded`: the requests and failures of each host.
fn caddy(loaded: &str, hosts: &[(&str, u64, u64)]) -> String {
    let mut text = format!("caddy_config_last_reload_success_timestamp_seconds {loaded}\n");
    for (host, requests, failures) in hosts {
        let labels = format!("handler=\"subroute\",host=\"{host}\"");
        write!(
            text,
            "caddy_http_requests_total{{{labels},server=\"orbit\"}} {requests}
caddy_http_request_duration_seconds_count{{code=\"500\",{labels},method=\"GET\",server=\"orbit\"}} {failures}\n"
        )
        .unwrap();
    }
    text
}

fn private(id: i64, domain: &str) -> Value {
    json!({"id": id, "domain": domain, "publication": "private", "upstream": "http://10.0.0.5:8080"})
}

fn public(id: i64, domain: &str, upstream: &str) -> Value {
    json!({"id": id, "domain": domain, "publication": "public", "upstream": upstream})
}

/// A machine with these sites that Metrics reads, under the rule of a Cluster.
fn serving(sites: &[Value], rule: Value) -> State {
    let sites: serde_json::Map<_, _> = sites
        .iter()
        .map(|site| (site["id"].to_string(), site.clone()))
        .collect();
    let listener = json!({"scraper": "10.44.0.9", "port": 19101});
    let mut state = json!({"sites": sites, "metrics_listener": listener});
    if !rule.is_null() {
        state["clusters"] = json!({"1": rule});
    }
    serde_json::from_value(state).unwrap()
}

/// What a member gets while the Router at `10.44.0.3` brings the visitors of its private sites.
fn member() -> Value {
    json!({"member_sources": ["10.44.0.3"], "router_sources": [], "proxies": []})
}

/// What a Router gets that forwards these names of a member.
fn router(names: &[(&str, i64)]) -> Value {
    let proxies = names.iter().map(
        |(domain, route)| json!({"domain": domain, "upstream": "10.44.0.4:443", "route": route}),
    );
    json!({"member_sources": [], "router_sources": ["10.44.0.0/24"], "proxies": proxies.collect::<Vec<_>>()})
}

fn totals(ledger: &Ledger) -> Vec<(i64, u64, u64)> {
    let routes = ledger.routes.iter();
    routes
        .map(|(id, one)| (*id, one.total.requests, one.total.failures))
        .collect()
}

/// A ledger that looked at `state` before anything was counted.
fn looked(state: &State) -> Ledger {
    let mut ledger = Ledger::default();
    ledger.count(state, &caddy("1", &[]), NOW);
    ledger
}

/// The Router counts what it forwards, with the failures that only it saw, and the machine behind counts none of it, whenever each of
/// them looks (F3). A new Router goes on with its own count, and the one before keeps what it had (F6).
#[test]
fn a_request_counts_on_the_machine_that_the_visitor_reached() {
    const SITE: &str = "feature-a.shop.test";
    let (first, second) = (
        serving(&[], router(&[(SITE, 7)])),
        serving(&[], router(&[(SITE, 7)])),
    );
    let behind = serving(&[private(7, SITE)], member());
    let (mut old, mut new, mut app) = (looked(&first), looked(&second), looked(&behind));
    // One request that failed just before the hour. The Router is looked at before it ends, the member after.
    old.count(&first, &caddy("1", &[(SITE, 1, 1)]), NOW + 50);
    app.count(&behind, &caddy("1", &[(SITE, 1, 1)]), NOW + 70);
    assert_eq!((totals(&old), totals(&app)), (vec![(7, 1, 1)], vec![]));
    // Ten more, and two that never came through.
    old.count(&first, &caddy("1", &[(SITE, 13, 3)]), NOW + 110);
    app.count(&behind, &caddy("1", &[(SITE, 11, 1)]), NOW + 130);
    // The other Router takes over.
    new.count(&second, &caddy("1", &[(SITE, 4, 0)]), NOW + 170);
    old.count(&serving(&[], Value::Null), &caddy("2", &[]), NOW + 170);
    app.count(&behind, &caddy("1", &[(SITE, 15, 1)]), NOW + 190);
    assert_eq!(
        (totals(&old), totals(&new), totals(&app)),
        (vec![(7, 13, 3)], vec![(7, 4, 0)], vec![])
    );
}

/// A machine counts its public sites, and its private ones while no Router brings their visitors. What is no Route here is nowhere.
#[test]
fn only_what_visitors_reach_here_first_is_counted() {
    let sites = [
        public(1, "shop.example", "http://127.0.0.1:3000"),
        private(2, "tool.test"),
    ];
    let counted = caddy(
        "1",
        &[
            ("shop.example", 5, 1),
            ("tool.test", 3, 0),
            ("invented.example", 9, 9),
            ("_other", 9, 9),
        ],
    );
    let direct = json!({"member_sources": ["10.44.0.3"], "router_sources": [], "proxies": [],
        "direct_clients": [{"domain": "tool.test", "clients": ["10.44.0.0/24"]}]});
    for (rule, expected) in [
        (Value::Null, vec![(1, 5, 1), (2, 3, 0)]),
        (member(), vec![(1, 5, 1)]),
        // In direct mode visitors come themselves, also while a former Router still gets in.
        (direct, vec![(1, 5, 1), (2, 3, 0)]),
    ] {
        let state = serving(&sites, rule);
        let mut ledger = looked(&state);
        ledger.count(&state, &counted, NOW + 300);
        assert_eq!(totals(&ledger), expected);
        let shown = ledger.render(NOW + 300);
        for host in ["shop", "tool", "invented", "other"] {
            assert!(!shown.contains(host), "{shown}");
        }
    }
    // A Router from before the Hub named the Routes counts nothing for them. Once it does, they count from then on, though that is no
    // change of Caddy's own configuration.
    let unnamed = json!({"member_sources": [], "router_sources": [],
        "proxies": [{"domain": "tool.test", "upstream": "10.44.0.4:443"}]});
    let state = serving(&[], unnamed);
    let mut ledger = looked(&state);
    ledger.count(&state, &counted, NOW + 300);
    assert_eq!(totals(&ledger), []);
    let named = serving(&[], router(&[("tool.test", 2)]));
    ledger.count(&named, &counted, NOW + 360);
    ledger.count(&named, &caddy("1", &[("tool.test", 5, 1)]), NOW + 420);
    assert_eq!(totals(&ledger), [(2, 2, 1)]);
}

/// A Route that another one forwards to has its own visitors and those of the other (F2). On a Router they go to the member without
/// passing the name behind, so they are counted for it there.
#[test]
fn a_route_that_another_one_forwards_to_counts_for_both() {
    let front = || public(1, "shop.example", "https://shop.prod");
    let state = serving(&[front()], router(&[("shop.prod", 2), ("other.prod", 3)]));
    let mut ledger = looked(&state);
    let counted = [
        ("shop.example", 20, 2),
        ("shop.prod", 4, 1),
        ("other.prod", 6, 0),
    ];
    ledger.count(&state, &caddy("1", &counted), NOW + 60);
    assert_eq!(totals(&ledger), [(1, 20, 2), (2, 24, 3), (3, 6, 0)]);

    // What the edge cache answers itself is not forwarded.
    let mut cached = front();
    cached["edge_cache"] = json!({"purge_token": "0123456789abcdef0123456789abcdef"});
    let state = serving(&[cached], router(&[("shop.prod", 2)]));
    let mut ledger = looked(&state);
    let asked = "caddy_http_requests_total{handler=\"reverse_proxy\",host=\"shop.example\",server=\"edge_cache_origin\"} 3\n";
    let text = caddy("1", &[("shop.example", 20, 0)]) + asked;
    ledger.count(&state, &text, NOW + 60);
    assert_eq!(totals(&ledger), [(1, 20, 0), (2, 3, 0)]);

    // The machine behind another one that is no Router gets the name itself, and counts it.
    let state = serving(&[private(2, "shop.prod")], Value::Null);
    let mut ledger = looked(&state);
    ledger.count(&state, &caddy("1", &[("shop.prod", 24, 3)]), NOW + 60);
    assert_eq!(totals(&ledger), [(2, 24, 3)]);
}

/// Caddy forgets its counters with each change. What it has after that is all new, also when it is as much as before or more.
#[test]
fn a_reload_of_caddy_loses_and_doubles_nothing_that_was_seen() {
    let state = serving(&[private(1, "a.test"), private(2, "b.test")], Value::Null);
    let mut ledger = looked(&state);
    for (loaded, hosts, expected) in [
        ("1", vec![("a.test", 5, 1)], [(1, 5, 1), (2, 0, 0)]),
        ("1", vec![("a.test", 5, 1)], [(1, 5, 1), (2, 0, 0)]),
        ("2", vec![("a.test", 5, 1)], [(1, 10, 2), (2, 0, 0)]),
        (
            "3",
            vec![("a.test", 9, 0), ("b.test", 1, 1)],
            [(1, 19, 2), (2, 1, 1)],
        ),
        ("4", vec![], [(1, 19, 2), (2, 1, 1)]),
        ("4", vec![("b.test", 2, 0)], [(1, 19, 2), (2, 3, 1)]),
    ] {
        ledger.count(&state, &caddy(loaded, &hosts), NOW + 300);
        assert_eq!(totals(&ledger), expected, "{loaded} {hosts:?}");
    }
}

/// A Route goes on under another domain. One that takes the domain it had begins with nothing, within the same minute too (F1).
#[test]
fn a_domain_that_goes_to_another_route_brings_nothing_along() {
    let before = serving(
        &[private(1, "name.test"), private(2, "b.test")],
        Value::Null,
    );
    let after = serving(
        &[private(1, "renamed.test"), private(2, "name.test")],
        Value::Null,
    );
    let mut ledger = looked(&before);
    ledger.count(
        &before,
        &caddy("1", &[("name.test", 7, 7), ("b.test", 1, 0)]),
        NOW + 60,
    );
    ledger.count(
        &after,
        &caddy("2", &[("name.test", 2, 0), ("renamed.test", 3, 0)]),
        NOW + 90,
    );
    assert_eq!(totals(&ledger), [(1, 10, 7), (2, 3, 0)]);
}

/// Prometheus sees each counter begin at zero, however soon the first requests came, and sees the last of a Route that left.
#[test]
fn a_route_begins_at_zero_and_is_seen_to_its_end() {
    let state = serving(&[private(1, "a.test")], Value::Null);
    let gone = serving(&[], Value::Null);
    let shows = |ledger: &Ledger, now| {
        let text = ledger.render(now);
        let line = text.lines().find(|line| line.contains("requests_total{"));
        line.map(|line| line.rsplit_once(' ').unwrap().1.to_owned())
    };
    let mut ledger = looked(&gone);
    ledger.count(&state, &caddy("2", &[("a.test", 4, 0)]), NOW);
    assert_eq!(shows(&ledger, NOW).as_deref(), Some("0"));
    assert_eq!(shows(&ledger, NOW + 119).as_deref(), Some("0"));
    assert_eq!(shows(&ledger, NOW + 120).as_deref(), Some("4"));
    // It leaves, comes back and goes on, and leaves for good.
    ledger.count(&gone, &caddy("3", &[]), NOW + 200);
    assert_eq!(shows(&ledger, NOW + 200).as_deref(), Some("4"));
    ledger.count(&state, &caddy("4", &[("a.test", 1, 0)]), NOW + 300);
    assert_eq!(shows(&ledger, NOW + 300).as_deref(), Some("5"));
    ledger.count(&gone, &caddy("5", &[]), NOW + 400);
    ledger.count(&gone, &caddy("5", &[]), NOW + 999);
    assert_eq!(shows(&ledger, NOW + 999).as_deref(), Some("5"));
    ledger.count(&gone, &caddy("5", &[]), NOW + 1000);
    assert_eq!(shows(&ledger, NOW + 1000), None);
    assert_eq!(ledger.render(NOW), "");
}

/// The counts are on disk before they are shown, so an agent that starts again neither loses nor repeats any. Without a ledger it
/// begins at zero with what Caddy has: nobody knows when that was.
#[test]
fn the_counts_survive_a_start_of_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let agent = || RouteRequests::at(path("ledger"), path("shown"));
    let state = serving(&[private(1, "a.test")], Value::Null);
    let look = |agent: &RouteRequests, loaded, requests, now| {
        let text = caddy(loaded, &[("a.test", requests, 1)]);
        agent.record(&state, &text, NOW + now).unwrap();
        std::fs::read_to_string(path("shown")).unwrap()
    };
    let shows = |requests: u64, failures: u64| {
        format!(
            "# TYPE orbit_route_requests_total counter\norbit_route_requests_total{{route=\"1\"}} {requests}
# TYPE orbit_route_failures_total counter\norbit_route_failures_total{{route=\"1\"}} {failures}\n"
        )
    };
    let first = agent();
    assert_eq!(look(&first, "1", 100, 0), shows(0, 0));
    assert_eq!(look(&first, "1", 105, 200), shows(5, 0));
    first.withdraw();
    assert!(!path("shown").exists());
    // While it was away: three more, and in the next start a change of Caddy's configuration.
    assert_eq!(look(&agent(), "1", 108, 260), shows(8, 0));
    assert_eq!(look(&agent(), "2", 2, 320), shows(10, 1));
    assert_eq!(look(&agent(), "2", 2, 380), shows(10, 1));
    std::fs::write(path("ledger"), "{not json").unwrap();
    assert_eq!(look(&agent(), "2", 9, 440), shows(0, 0));

    // Without Metrics nothing is kept.
    let off = State::default();
    agent().record(&off, &caddy("2", &[]), NOW).unwrap();
    assert!(!path("shown").exists() && !path("ledger").exists());
}

/// With a real Caddy: the same look serves idle sleep and the counts, over a change of the configuration, and what it costs with a
/// hundred Routes. A Caddy that does not answer leaves nothing that looks measured.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_CADDY"]
async fn a_look_at_a_real_caddy_counts_each_request_once() {
    let live = Live::start().await;
    let app = backend("app").await;
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name);
    let requests = Arc::new(RouteRequests::at(path("ledger"), path("shown")));
    let listener = orbit_caddy::MetricsListener {
        scraper: [127, 0, 0, 1].into(),
        port: 0,
    };
    live.caddy
        .set_metrics_listener(Some(listener))
        .await
        .unwrap();
    let mut gone = private(2, "gone.orbit");
    gone["upstream"] = json!("http://127.0.0.1:1");
    let gone: orbit_caddy::Site = serde_json::from_value(gone).unwrap();
    let sites = |port| {
        let mut sites = vec![dev(1, "a.orbit", port), gone.clone()];
        sites.extend((3..=100).map(|id| dev(id, &format!("site-{id}.orbit"), port)));
        sites
    };
    live.caddy.reconcile(sites(app), &[]).await.unwrap();
    answer(live.http, "a.orbit", |status, _| status == 200).await;
    requests.look(&live.caddy).await.unwrap();
    let total = |id: i64| {
        let held = requests.ledger.lock().unwrap();
        held.as_ref().unwrap().routes[&id].total
    };
    let before = total(1);
    let ask = async |host: &str, count: usize, status: u16| {
        for _ in 0..count {
            assert_eq!(answer(live.http, host, |_, _| true).await.0, status);
        }
    };
    ask("a.orbit", 20, 200).await;
    ask("gone.orbit", 3, 502).await;
    let (_, hosts) = requests.look(&live.caddy).await.unwrap();
    assert!(hosts["a.orbit"] >= 20, "idle sleep has its counts");
    assert_eq!(total(1).requests - before.requests, 20);
    assert_eq!(
        total(2),
        Answers {
            requests: 3,
            failures: 3
        }
    );
    // Another upstream is a new configuration, and the counters begin again.
    let other = backend("other").await;
    live.caddy.reconcile(sites(other), &[]).await.unwrap();
    ask("a.orbit", 20, 200).await;
    for id in 3..=100 {
        ask(&format!("site-{id}.orbit"), 1, 200).await;
    }
    requests.look(&live.caddy).await.unwrap();
    assert_eq!(total(1).requests - before.requests, 40);
    assert_eq!(total(100).requests, 1);

    let size = live.caddy.admin().metrics().await.unwrap().len();
    let began = std::time::Instant::now();
    for _ in 0..20 {
        requests.look(&live.caddy).await.unwrap();
    }
    let look = began.elapsed() / 20;
    println!("a look at 100 Routes takes {look:?} for {size} bytes of counters");
    assert!(look < Duration::from_millis(500), "{look:?}");
    assert!(path("shown").exists());
    let silent = Caddy::new(
        path("no.sock"),
        live.caddy.base(),
        live.path().join("agent/caddy.json"),
    );
    requests.look(&silent).await.unwrap_err();
    assert!(!path("shown").exists() && path("ledger").exists());
}
