//! The reads of what ran: who gets the commands, which schedules a reader gets, and what is left without an answer of the node.

use orbit_proto::dashboard::{
    Change as Difference, Compared, Count,
    runs::{
        About, CallerResults, CommandResults, List, Lists, MAX_LISTED, Query, Reply,
        ScheduleResults,
    },
};
use uuid::Uuid;

use super::{
    routes::{Knows, READER, READER_IP, grant, place_metrics, testing_routes},
    *,
};
use crate::db::{counters, schedules as sdb};

const ACTIVITY: &str = "/api/v1/insights/activity";
const SCHEDULES: &str = "/api/v1/insights/schedules";

/// The answer of an agent for which each name ran seven times, and the schedules in the order of the question.
pub(super) fn told(params: &Value) -> Value {
    let query: Query = serde_json::from_value(params.clone()).unwrap();
    let seven = || Compared {
        current: whole(7.0),
        previous: whole(1.0),
        change: Difference::between(&whole(1.0), &whole(7.0)),
    };
    let lists = match &query.about {
        About::Activity { .. } => Lists::Activity {
            commands: list(vec![CommandResults {
                name: "node:update".into(),
                finished: seven(),
                failed: seven(),
                p50: seven(),
                p95: seven(),
                errors: Some(Vec::new()),
                most_failures: None,
            }]),
            callers: list(vec![CallerResults {
                name: "app".into(),
                finished: seven(),
                failed: seven(),
            }]),
        },
        About::Schedules { ids, .. } => {
            let found = ids.iter().map(|id| ScheduleResults {
                id: *id,
                finished: seven(),
                failed: seven(),
                longest: seven(),
            });
            Lists::Schedules {
                schedules: list(found.collect()),
            }
        }
    };
    let scraped = "2026-12-30T10:41:31Z".parse().unwrap();
    let reply = Reply::build(&query, Some(scraped), lists, |_, _, _| -> Count {
        whole(7.0)
    });
    serde_json::to_value(reply).unwrap()
}

fn list<T>(mut found: Vec<T>) -> List<T> {
    let more = found.len() > MAX_LISTED;
    found.truncate(MAX_LISTED);
    List {
        found,
        more,
        reasons: BTreeSet::new(),
    }
}

/// What the node was asked last, and how often it was asked about what ran.
async fn asked(app: &Application) -> (usize, Option<Query>) {
    let runs = state(app).await.bus.agent().unwrap().runs();
    let own = runs
        .iter()
        .filter(|one| one.kind == rpc::kind::METRICS_RUNS);
    let own: Vec<_> = own.collect();
    let last = own
        .last()
        .map(|one| serde_json::from_value(one.params.clone()).unwrap());
    (own.len(), last)
}

async fn show(app: &Application, schema: &str, path: &str, ip: Ipv4Addr) -> Value {
    let response = app.get(path).with_ip(ip).await;
    response.assert_ok();
    let shown = response.json()["data"].clone();
    crate::api::insights::tests::assert_fits(schema, &shown);
    shown
}

/// Who may not list every command gets no number of any, and the node is not even asked.
#[laravel::test(app = testing_routes)]
async fn only_hub_access_reads_the_commands_over_time(app: Application) {
    seed_metrics_node(&app).await;
    place_metrics().await;
    seed_node(&app, "app", Ipv4Addr::new(10, 44, 0, 14)).await;
    seed_node(&app, READER, READER_IP).await;
    for with_grant in [false, true] {
        if with_grant {
            grant("app").await;
        }
        for path in [ACTIVITY, "/api/v1/activities"] {
            let refused = app
                .get(format!("{path}?period=24h"))
                .with_ip(READER_IP)
                .await;
            refused.assert_status(403);
            let told = refused.text();
            assert!(
                !told.contains("node:update") && !told.contains("\"app\""),
                "{told}"
            );
        }
    }
    assert_eq!(asked(&app).await.0, 0);

    let all = show(
        &app,
        "InsightsActivity",
        &format!("{ACTIVITY}?period=7d"),
        SERVING_IP,
    )
    .await;
    assert_eq!(
        (&all["scope"], &all["only"]),
        (&json!("fleet"), &Value::Null)
    );
    assert_eq!(all["series"].as_array().unwrap().len(), 4);
    assert_eq!(all["series"][0]["current"]["values"], json!(vec![7.0; 56]));
    assert_eq!(all["commands"]["found"][0]["name"], "node:update");
    assert_eq!(
        all["callers"]["found"][0]["finished"]["current"]["value"],
        7.0
    );
    assert_eq!(all["sources"]["metrics"]["status"], "available");

    let one = format!("{ACTIVITY}?period=24h&by=caller&name=app");
    let one = show(&app, "InsightsActivity", &one, SERVING_IP).await;
    assert_eq!(one["only"], json!({"by": "caller", "name": "app"}));
    assert_eq!(one["series"].as_array().unwrap().len(), 2);
    let (times, query) = asked(&app).await;
    let about = json!(query.unwrap().about);
    assert_eq!((times, &about["only"]), (2, &one["only"]));

    for query in [
        "",
        "?period=1h",
        "?period=24h&by=command",
        "?period=24h&name=app",
        "?period=24h&by=node&name=app",
        "?period=24h&by=command&name=a%22%7D",
        "?period=24h&command=node:update",
    ] {
        let response = app.get(format!("{ACTIVITY}{query}")).await;
        response.assert_status(422);
    }
    assert_eq!(asked(&app).await.0, 2);
    let arguments = json!({"period": "24h", "by": "command", "name": "node:update"});
    let over_mcp = tool(&app, "insights-activity", arguments).await;
    assert_eq!(over_mcp["data"]["only"]["name"], "node:update");
}

/// Adds a Schedule in an Instance or on a node, and with `counted` a run of it.
async fn add(name: &str, instance_id: Option<i64>, node: Option<&str>, counted: bool) -> Uuid {
    let (id, now) = (Uuid::new_v4(), Utc::now());
    let schedule = sdb::Schedule {
        id: id.to_string(),
        instance_id,
        node: node.map(str::to_owned),
        working_directory: node.map(|_| "/".into()),
        user: node.map(|_| "orbit".into()),
        project_schedule_id: None,
        name: name.into(),
        calendar: "minutely".into(),
        command: "synthetic-hunter2".into(),
        timeout_seconds: 60,
        desired_timer_state: "enabled".into(),
        status: "active".into(),
        failed_step: None,
        error_code: None,
        created_at: now,
        updated_at: now,
        last_run: sdb::LastRun::default(),
    };
    sdb::save(&schedule).await.unwrap();
    if counted {
        count(&id).await;
    }
    id
}

/// Gives the schedule `id` counters of its own, as its first run does.
async fn count(id: &Uuid) {
    db::sql("INSERT INTO counter_labels (family, label_1, label_2) VALUES ('schedule', ?1, '')")
        .unwrap()
        .bind(id.to_string())
        .statement()
        .await
        .unwrap();
}

/// A reader gets the schedules that it may read, in the question, in the list and in whether there are more.
#[laravel::test(app = testing_routes)]
async fn a_reader_gets_the_runs_of_the_schedules_that_it_reaches(app: Application) {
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
    let queue = add("queue", Some(live), None, true).await;
    let parted = add("parted", Some(split), None, true).await;
    let backup = add("backup", None, Some("app"), true).await;
    let own = add("own", None, Some(READER), true).await;
    let never = add("never", None, Some("app"), false).await;
    let gone = add("gone", None, Some("app"), true).await;
    sdb::delete(&gone.to_string()).await.unwrap();
    let project = db::instances::get(live).await.unwrap().unwrap().project_id;
    let nightly = sdb::ProjectSchedule {
        id: Uuid::new_v4().to_string(),
        project_id: project,
        name: "nightly".into(),
        environments: Vec::new(),
        target_kind: sdb::TargetKind::Operation,
        enabled: true,
        concurrency: sdb::Concurrency::Forbid,
        spec: sdb::ProjectScheduleSpec::Operation {
            operation: "provider.check".into(),
            calendar: "daily".into(),
        },
        runs: sdb::ProjectScheduleRuns::default(),
    };
    sdb::save_project_schedule(&nightly, Utc::now())
        .await
        .unwrap();
    let nightly: Uuid = nightly.id.parse().unwrap();
    count(&nightly).await;

    let expect = async |ip, fleet: bool, expected: &[Uuid]| {
        let path = format!("{SCHEDULES}?period=24h");
        let shown = show(&app, "InsightsSchedules", &path, ip).await;
        let found = shown["schedules"]["found"].as_array().unwrap().iter();
        let found = found.map(|one| one["ref"]["id"].as_str().unwrap().parse().unwrap());
        let found: BTreeSet<Uuid> = found.collect();
        let expected: BTreeSet<Uuid> = expected.iter().copied().collect();
        assert_eq!(found, expected);
        let (_, query) = asked(&app).await;
        let About::Schedules { fleet: all, ids } = query.unwrap().about else {
            panic!("asked about something else")
        };
        assert_eq!((all, ids.into_iter().collect()), (fleet, expected));
        assert_eq!(shown["scope"], if fleet { "fleet" } else { "granted" });
        assert_eq!(shown["schedules"]["more"], false);
        for hidden in [&gone.to_string(), &never.to_string(), "hunter2"] {
            assert!(!shown.to_string().contains(hidden), "{hidden}");
        }
        shown
    };
    let all = expect(SERVING_IP, true, &[queue, parted, backup, own, nightly]).await;
    let named = |shown: &Value, name: &str| {
        let found = shown["schedules"]["found"].as_array().unwrap().iter();
        found
            .clone()
            .find(|one| one["name"] == name)
            .unwrap()
            .clone()
    };
    let shown = named(&all, "nightly");
    assert_eq!(
        shown["ref"],
        json!({"type": "project_schedule", "id": nightly})
    );
    assert_eq!(shown["target"], json!({"type": "project", "id": project}));
    let slug = shown["place"].as_str().unwrap();
    assert_eq!(
        shown["path"],
        format!("/api/v1/projects/{slug}/schedules/nightly")
    );
    let shown = named(&all, "queue");
    assert_eq!(shown["target"], json!({"type": "instance", "id": live}));
    for path in ["nightly", "queue"].map(|name| named(&all, name)["path"].clone()) {
        app.get(path.as_str().unwrap()).await.assert_ok();
    }

    // An Instance with a worker elsewhere needs a grant to both nodes, and nothing says that there is more.
    grant("app").await;
    let some = expect(READER_IP, false, &[queue, backup, own]).await;
    assert_eq!(named(&some, "backup")["place"], "app");
    assert_eq!(named(&some, "backup")["path"], Value::Null);
    for hidden in ["parted", "nightly", "worker"] {
        assert!(!some.to_string().contains(hidden), "{hidden}");
    }
    grant("worker").await;
    expect(READER_IP, false, &[queue, parted, backup, own]).await;
    // Being the node of an Instance is no grant to read it.
    let granted = db::access::add_grant("worker", NODE, Utc::now()).await;
    assert!(granted.unwrap());
    let before = asked(&app).await.0;
    let path = format!("{SCHEDULES}?period=24h");
    let worker = Ipv4Addr::new(10, 44, 0, 15);
    let nothing = show(&app, "InsightsSchedules", &path, worker).await;
    assert_eq!(nothing["series"], json!([]));
    let empty = json!({"found": [], "more": false, "reasons": []});
    assert_eq!(nothing["schedules"], empty);
    assert_eq!(asked(&app).await.0, before + 1);

    // The list is cut among those of the reader.
    for at in 0..20 {
        add(&format!("elsewhere-{at}"), None, Some(NODE), true).await;
    }
    expect(READER_IP, false, &[queue, parted, backup, own]).await;
    for at in 0..17 {
        add(&format!("here-{at}"), None, Some("app"), true).await;
    }
    let shown = show(&app, "InsightsSchedules", &path, READER_IP).await;
    assert_eq!(shown["schedules"]["found"].as_array().unwrap().len(), 20);
    assert_eq!(shown["schedules"]["more"], true);
    assert!(!shown.to_string().contains("elsewhere"));
    assert_eq!(counters::SCHEDULES, 128);
}

/// Without an answer of the Metrics node each read is there and says why, also while that node's agent does not know the question.
#[laravel::test(app = testing_routes)]
async fn what_ran_is_unavailable_while_the_agent_does_not_know_the_question(app: Application) {
    let reads = [
        ("InsightsActivity", ACTIVITY),
        ("InsightsSchedules", SCHEDULES),
    ];
    let expect = async |reason: &str| {
        for (schema, path) in reads {
            let shown = show(&app, schema, &format!("{path}?period=30d"), SERVING_IP).await;
            let gap = json!({"status": "unavailable", "reason": reason, "observed_at": null});
            assert_eq!(shown["sources"]["metrics"], gap, "{path}");
            assert_eq!(
                shown["series"][0]["current"]["values"],
                json!(vec![Value::Null; 30])
            );
            let list = if path == ACTIVITY {
                "commands"
            } else {
                "schedules"
            };
            let unread = json!({"found": [], "more": false, "reasons": ["unavailable"]});
            assert_eq!(shown[list], unread);
            assert!(!shown.to_string().contains("hunter2"), "{shown}");
        }
    };
    seed_node(&app, NODE, NODE_IP).await;
    add("own", None, Some(NODE), true).await;
    expect("disabled").await;
    app.post("/api/v1/extensions/metrics/enable")
        .await
        .assert_ok();
    expect("not_configured").await;
    place_metrics().await;
    let knows = app.resolve::<Knows>().await;
    knows.0.store(false, Ordering::Relaxed);
    expect("unavailable").await;
    knows.0.store(true, Ordering::Relaxed);
    for (schema, path) in reads {
        let shown = show(&app, schema, &format!("{path}?period=30d"), SERVING_IP).await;
        assert_eq!(shown["sources"]["metrics"]["status"], "available");
    }
    let over_mcp = tool(&app, "insights-schedules", json!({"period": "30d"})).await;
    assert_eq!(over_mcp["data"]["schedules"]["found"][0]["name"], "own");
    app.get(format!("{SCHEDULES}?period=1h"))
        .await
        .assert_status(422);
    seed_node(&app, READER, READER_IP).await;
    let refused = app
        .get(format!("{SCHEDULES}?period=24h"))
        .with_ip(READER_IP)
        .await;
    refused.assert_status(403);
}
