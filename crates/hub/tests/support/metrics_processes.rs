//! The read of Processes over time: which ones a reader gets, and what is left while the Metrics node has no answer.

use orbit_proto::dashboard::{
    Change as Difference, Compared, Count,
    processes::{Highest, MAX_LISTED, MAX_OVER_TIME, ProcessUse, Processes, Query, Reply},
};

use super::{
    routes::{Knows, READER, READER_IP, grant, place_metrics, testing_routes},
    *,
};
use crate::db::processes as pdb;

const PATH: &str = "/api/v1/insights/processes";

/// The answer of an agent for which each Process has as much of everything as its ID, in the order of the question.
pub(super) fn told(params: &Value) -> Value {
    let query: Query = serde_json::from_value(params.clone()).unwrap();
    let both = |value: f64| Compared {
        current: whole(value),
        previous: whole(1.0),
        change: Difference::between(&whole(1.0), &whole(value)),
    };
    let highest = |value| Highest {
        compared: both(value),
        at: Some(query.current().start),
    };
    let ids: Vec<i64> = query.processes.iter().map(|one| one.id).collect();
    let found = ids.iter().take(MAX_LISTED).map(|&id| ProcessUse {
        id,
        restarts: both(id as f64),
        cpu: highest(id as f64),
        memory: highest(id as f64),
    });
    let processes = Processes {
        found: found.collect(),
        more: ids.len() > MAX_LISTED,
        reasons: BTreeSet::new(),
    };
    let leaders = &ids[..ids.len().min(MAX_OVER_TIME)];
    let scraped = "2026-12-30T10:41:31Z".parse().unwrap();
    let all = ids.iter().sum::<i64>() as f64;
    let count = |_, id: Option<i64>, _| -> Count { whole(id.map_or(all, |id| id as f64)) };
    let reply = Reply::build(&query, Some(scraped), processes, [leaders, leaders], count);
    serde_json::to_value(reply).unwrap()
}

/// What the node was asked last.
async fn asked(app: &Application) -> Query {
    let runs = state(app).await.bus.agent().unwrap().runs();
    let own = runs.iter().rev();
    let mut own = own.filter(|one| one.kind == rpc::kind::METRICS_PROCESSES);
    serde_json::from_value(own.next().unwrap().params.clone()).unwrap()
}

async fn show(app: &Application, period: &str, ip: Ipv4Addr) -> Value {
    let response = app.get(format!("{PATH}?period={period}")).with_ip(ip).await;
    response.assert_ok();
    let shown = response.json()["data"].clone();
    crate::api::insights::tests::assert_fits("InsightsProcesses", &shown);
    shown
}

async fn add(name: &str, node: &str, instance_id: Option<i64>) -> i64 {
    let environment = json!({"environment": {"TOKEN": "synthetic-hunter2"}});
    let new = pdb::NewProcess {
        node: node.into(),
        instance_id,
        project_process_id: None,
        name: name.into(),
        runtime: "systemd".into(),
        spec: environment.as_object().unwrap().clone(),
        desired_state: "running".into(),
    };
    pdb::insert_process(&new, Utc::now()).await.unwrap().id
}

/// A reader gets the Processes that it may read: in the question, and so in the total, the leaders, the list and whether there are more.
#[laravel::test(app = testing_routes)]
async fn a_reader_gets_the_processes_that_it_reaches_over_time(app: Application) {
    use orbit_hub_test_support::instance_on;

    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(14, "app"), (15, "worker")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    let active = db::instances::status::ACTIVE;
    let on = async |slug| instance_on("app", slug, "laravel-app", active).await;
    let (live, split) = (on("live").await, on("split").await);
    db::sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = 'worker') WHERE id = ?1")
        .unwrap()
        .bind(split)
        .statement()
        .await
        .unwrap();
    let queue = add("queue", "app", Some(live)).await;
    let parted = add("parted", "worker", Some(split)).await;
    let cache = add("cache", "app", None).await;
    let own = add("own", READER, None).await;
    let gone = add("gone", "app", None).await;
    pdb::delete_process(gone).await.unwrap();

    let expect = async |ip, fleet: bool, expected: &[i64]| {
        let shown = show(&app, "24h", ip).await;
        let ids = |rows: &Value| -> Vec<i64> {
            let rows = rows.as_array().unwrap().iter();
            rows.map(|one| one["ref"]["id"].as_i64().unwrap()).collect()
        };
        assert_eq!(ids(&shown["processes"]["found"]), expected);
        assert_eq!(ids(&shown["cpu"]), expected);
        assert_eq!(ids(&shown["memory"]), expected);
        assert_eq!(shown["processes"]["more"], false);
        let query = asked(&app).await;
        let of: Vec<i64> = query.processes.iter().map(|one| one.id).collect();
        assert_eq!(of, expected);
        let total = expected.iter().sum::<i64>() as f64;
        assert_eq!(shown["series"][0]["current"]["value"], total);
        assert_eq!(shown["scope"], if fleet { "fleet" } else { "granted" });
        // What a list of Processes has for it is the same.
        let listed = app
            .get("/api/v1/processes?limit=200")
            .with_ip(ip)
            .await
            .json();
        let listed = listed["data"].as_array().unwrap().iter();
        let listed = listed.map(|one| one["id"].as_i64().unwrap());
        assert_eq!(listed.collect::<Vec<_>>(), expected);
        let text = shown.to_string();
        assert!(
            !text.contains("gone") && !text.contains("hunter2"),
            "{text}"
        );
        shown
    };
    let all = expect(SERVING_IP, true, &[queue, parted, cache, own]).await;
    let found = &all["processes"]["found"];
    let instance = db::instances::get(live).await.unwrap().unwrap();
    assert_eq!(found[0]["ref"], json!({"type": "process", "id": queue}));
    assert_eq!(found[0]["name"], "queue");
    assert_eq!(found[0]["target"], json!({"type": "instance", "id": live}));
    assert_eq!(found[0]["target_name"], instance.name);
    assert_eq!(found[0]["place"], "live");
    assert_eq!(found[2]["target"]["type"], "node");
    assert_eq!(
        (&found[2]["target_name"], &found[2]["place"]),
        (&json!("app"), &json!("app"))
    );
    assert_eq!(all["cpu"][0]["target_name"], found[0]["target_name"]);
    assert_eq!(asked(&app).await.processes[0].instance, Some(live));

    // An Instance with a worker elsewhere needs a grant to both nodes, and nothing says that there is more.
    grant("app").await;
    let some = expect(READER_IP, false, &[queue, cache, own])
        .await
        .to_string();
    assert!(
        !some.contains("parted") && !some.contains("worker"),
        "{some}"
    );
    grant("worker").await;
    expect(READER_IP, false, &[queue, parted, cache, own]).await;
    // Being the node of an Instance is no grant to read it.
    db::access::add_grant("worker", NODE, Utc::now())
        .await
        .unwrap();
    let nothing = show(&app, "7d", Ipv4Addr::new(10, 44, 0, 15)).await;
    let empty = json!({"found": [], "more": false, "reasons": []});
    assert_eq!(
        (&nothing["series"], &nothing["processes"]),
        (&json!([]), &empty)
    );
    assert_eq!(nothing["sources"]["metrics"]["status"], "available");

    // The list is cut among those of the reader.
    for at in 0..51 {
        add(&format!("elsewhere-{at}"), NODE, None).await;
    }
    expect(READER_IP, false, &[queue, parted, cache, own]).await;
    for at in 0..47 {
        add(&format!("here-{at}"), "app", None).await;
    }
    let shown = show(&app, "24h", READER_IP).await;
    assert_eq!(shown["processes"]["found"].as_array().unwrap().len(), 50);
    assert_eq!(shown["processes"]["more"], true);
    assert_eq!(shown["cpu"].as_array().unwrap().len(), 5);
    assert!(!shown.to_string().contains("elsewhere"));
}

/// Without an answer of the Metrics node the read is there and says why, also while that node's agent does not know the question.
#[laravel::test(app = testing_routes)]
async fn processes_are_unavailable_while_the_agent_does_not_know_the_question(app: Application) {
    let expect = async |reason: &str| {
        let shown = show(&app, "30d", SERVING_IP).await;
        let gap = json!({"status": "unavailable", "reason": reason, "observed_at": null});
        assert_eq!(shown["sources"]["metrics"], gap);
        let values = &shown["series"][0]["current"]["values"];
        assert_eq!(values, &json!(vec![Value::Null; 30]));
        let unread = json!({"found": [], "more": false, "reasons": ["unavailable"]});
        assert_eq!(shown["processes"], unread);
        assert!(!shown.to_string().contains("hunter2"), "{shown}");
    };
    seed_node(&app, NODE, NODE_IP).await;
    add("own", NODE, None).await;
    expect("disabled").await;
    let on = app.post("/api/v1/extensions/metrics/enable").await;
    on.assert_ok();
    expect("not_configured").await;
    place_metrics().await;
    let knows = app.resolve::<Knows>().await;
    knows.0.store(false, Ordering::Relaxed);
    expect("unavailable").await;
    knows.0.store(true, Ordering::Relaxed);
    let over_mcp = tool(&app, "insights-processes", json!({"period": "30d"})).await;
    assert_eq!(
        over_mcp["data"]["sources"]["metrics"]["status"],
        "available"
    );
    assert_eq!(over_mcp["data"]["processes"]["found"][0]["name"], "own");
    for query in ["", "?period=1h", "?period=24h&process=1"] {
        app.get(format!("{PATH}{query}")).await.assert_status(422);
    }
    seed_node(&app, READER, READER_IP).await;
    let refused = app
        .get(format!("{PATH}?period=24h"))
        .with_ip(READER_IP)
        .await;
    refused.assert_status(403);
}
