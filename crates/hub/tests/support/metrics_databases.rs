//! The read of the database servers and the sizes in the list of databases: which ones a reader gets, and what is left without an answer
//! of the Metrics node or a report of the machine.

use orbit_proto::{
    dashboard::{
        Change as Difference, Compared, Reason,
        databases::{DatabaseUse, Highest, Query, Reply, ServerUse},
        runs::{List, MAX_LISTED},
    },
    state::NodeState,
};

use super::{
    routes::{Knows, READER, READER_IP, grant, place_metrics, testing_routes},
    *,
};
use crate::db::databases as ddb;

const PATH: &str = "/api/v1/insights/databases";
const LIST: &str = "/api/v1/database-connections";

/// The answer of an agent for which every server was half full and every database had seven slow queries.
pub(super) fn told(params: &Value) -> Value {
    let query: Query = serde_json::from_value(params.clone()).unwrap();
    let seven = || Compared {
        current: whole(7.0),
        previous: whole(1.0),
        change: Difference::between(&whole(1.0), &whole(7.0)),
    };
    let servers = query.servers.iter().map(|one| ServerUse {
        id: one.id,
        connections: Reply::connections(&query, |_| whole(0.5)),
        highest: Some(Highest {
            value: 0.9,
            at: query.end,
        }),
        limit: Some(100.0),
        slow_queries: seven(),
    });
    let databases = query.databases.iter().map(|one| DatabaseUse {
        id: one.id,
        slow_queries: seven(),
    });
    let (servers, databases) = (list(servers.collect()), list(databases.collect()));
    let scraped = "2026-12-30T10:41:31Z".parse().unwrap();
    let reply = Reply::build(&query, Some(scraped), servers, databases, |_| whole(7.0));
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

/// Adds an active server on `node` with these databases, and returns its ID and theirs.
async fn add(slug: &str, node: &str, driver: &str, databases: &[&str]) -> (i64, Vec<i64>) {
    let now = Utc::now();
    let port = 5432 + ddb::list_servers(None, 100).await.unwrap().len() as i64;
    let server = ddb::upsert_server(slug, driver, node, "18", port, now).await;
    let server = server.unwrap().unwrap();
    ddb::root_password(server, "synthetic-hunter2")
        .await
        .unwrap();
    ddb::set_server_active(server, "10.0.0.5", None, now)
        .await
        .unwrap();
    let mut ids = Vec::new();
    for name in databases {
        ids.push(add_database(name, server, driver).await);
    }
    (server, ids)
}

async fn add_database(slug: &str, server: i64, driver: &str) -> i64 {
    let name = slug.replace('-', "_");
    let new = ddb::NewDatabase {
        slug,
        driver,
        server_id: server,
        database: &name,
        locale: None,
        username: &format!("login_{name}"),
        password: "synthetic-hunter2",
        acl_rules: None,
    };
    let id = ddb::insert_database(&new, Utc::now())
        .await
        .unwrap()
        .unwrap();
    ddb::set_database_status(id, "active", Utc::now())
        .await
        .unwrap();
    id
}

async fn show(app: &Application, path: &str, ip: Ipv4Addr) -> Value {
    let response = app.get(path).with_ip(ip).await;
    response.assert_ok();
    let shown = response.json();
    assert!(!shown.to_string().contains("hunter2"), "{shown}");
    shown
}

/// The names in `list`, in their order.
fn names(list: &Value, by: &str) -> Vec<String> {
    let all = list.as_array().unwrap().iter();
    all.map(|one| one[by].as_str().unwrap().to_owned())
        .collect()
}

/// A reader gets exactly the servers on the nodes that it reaches with their databases, in the question, in both lists and in whether
/// there are more.
#[laravel::test(app = testing_routes)]
async fn a_reader_gets_the_database_servers_that_it_reaches(app: Application) {
    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(12, "database-1"), (14, "database-2")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    let (main, shops) = add("main", "database-1", "pgsql", &["shop", "blog"]).await;
    let (secret, _) = add("secret-server", "database-2", "pgsql", &["secret-base"]).await;
    let (own, _) = add("own", READER, "redis", &["cache"]).await;
    let failed = add("half-made", "database-1", "mysql", &[]).await.0;
    ddb::set_server_status(failed, "failed", None, Utc::now())
        .await
        .unwrap();

    let day = format!("{PATH}?period=24h");
    let expect = async |ip, servers: &[&str], databases: &[&str]| {
        let shown = show(&app, &day, ip).await["data"].clone();
        crate::api::insights::tests::assert_fits("InsightsDatabases", &shown);
        assert_eq!(names(&shown["servers"]["found"], "name"), servers);
        assert_eq!(names(&shown["databases"]["found"], "name"), databases);
        // The node is asked about these and no other, and never by a slug or a login.
        let asked = state(&app).await.bus.agent().unwrap().runs().pop().unwrap();
        assert_eq!(
            (&*asked.kind, &*asked.node),
            (rpc::kind::METRICS_DATABASES, NODE)
        );
        let query: Query = serde_json::from_value(asked.params.clone()).unwrap();
        assert_eq!(
            (query.servers.len(), query.databases.len()),
            (servers.len(), databases.len())
        );
        for name in [servers, databases].concat() {
            assert!(
                !asked.params.to_string().contains(&format!("\"{name}\"")),
                "{name}"
            );
        }
        assert!(!asked.params.to_string().contains("login_"));
        shown
    };
    let all = expect(
        SERVING_IP,
        &["main", "secret-server", "own"],
        &["shop", "blog", "secret-base", "cache"],
    )
    .await;
    assert_eq!(
        (&all["scope"], &all["slow_seconds"]),
        (&json!("fleet"), &json!(1))
    );
    assert_eq!(all["sources"]["metrics"]["status"], "available");
    let first = &all["servers"]["found"][0];
    let node = db::node_ids::require("database-1")
        .await
        .unwrap()
        .to_string();
    assert_eq!(first["ref"], json!({"type": "database_server", "id": main}));
    assert_eq!(first["target"], json!({"type": "node", "id": node}));
    assert_eq!(
        (&first["place"], &first["driver"]),
        (&json!("database-1"), &json!("pgsql"))
    );
    assert_eq!(
        (&first["limit"], &first["highest"]["value"]),
        (&json!(100), &json!(0.9))
    );
    assert_eq!(first["connections"]["metric"], "database_connections");
    assert_eq!(
        first["connections"]["current"]["values"],
        json!(vec![0.5; 24])
    );
    let shop = &all["databases"]["found"][0];
    assert_eq!(shop["ref"], json!({"type": "database", "id": shops[0]}));
    assert_eq!(shop["target"], first["ref"]);
    assert_eq!(
        (&shop["place"], &shop["slow_queries"]["current"]["value"]),
        (&json!("main"), &json!(7.0))
    );
    assert_eq!(all["series"][0]["metric"], "slow_queries");
    for path in [&first["path"], &shop["path"]] {
        app.get(path.as_str().unwrap()).await.assert_ok();
    }

    grant("database-1").await;
    let some = expect(READER_IP, &["main", "own"], &["shop", "blog", "cache"]).await;
    assert_eq!(
        (&some["scope"], &some["servers"]["found"][0]["path"]),
        (&json!("granted"), &Value::Null)
    );
    assert_eq!(
        (&some["servers"]["more"], &some["databases"]["more"]),
        (&json!(false), &json!(false))
    );
    for hidden in ["secret", "database-2"] {
        assert!(!some.to_string().contains(hidden), "{hidden}");
    }
    let found = some["servers"]["found"].as_array().unwrap().iter();
    let ids: Vec<_> = found
        .map(|one| one["ref"]["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, [main, own]);

    // The lists are cut among those of the reader.
    for at in 0..50 {
        add_database(&format!("secret-{at}"), secret, "pgsql").await;
    }
    expect(READER_IP, &["main", "own"], &["shop", "blog", "cache"]).await;
    for at in 0..48 {
        add_database(&format!("more-{at}"), main, "pgsql").await;
    }
    let shown = show(&app, &day, READER_IP).await["data"].clone();
    assert_eq!(shown["databases"]["found"].as_array().unwrap().len(), 50);
    assert_eq!(shown["databases"]["more"], true);
    assert!(!shown.to_string().contains("secret"));
}

/// What `node` reports about its databases; none from an agent that does not measure them.
async fn report(app: &Application, node: &str, sizes: Option<Value>) {
    let mut report =
        json!({"node": node, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "s"});
    if let Some(sizes) = sizes {
        report["database_sizes"] = sizes;
    }
    let report: NodeState = serde_json::from_value(report).unwrap();
    state(app).await.node_states.record(report, Utc::now());
}

/// The list has the size that the server of each database last said and when. A reader gets only the databases that it reaches, which is
/// decided before the list is cut, and learns nothing of the others.
#[laravel::test(app = testing_routes)]
async fn the_list_of_databases_has_their_sizes_for_what_the_reader_reaches(app: Application) {
    for (host, node) in [(12, "database-1"), (14, "database-2"), (15, "database-3")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    let (_, main) = add("main", "database-1", "pgsql", &["a-shop", "c-blog"]).await;
    add("secret-server", "database-2", "pgsql", &["b-secret"]).await;
    add("cache", "database-1", "redis", &["d-cache"]).await;
    add("older", "database-3", "mysql", &["e-older"]).await;
    let at = "2026-12-30T10:12:00Z";
    let size = json!({"bytes": 73_400_320, "observed_at": at});
    let sizes = Value::Object([(main[0].to_string(), size)].into_iter().collect());
    report(&app, "database-1", Some(sizes)).await;
    report(&app, "database-3", None).await;

    let unknown = |reason: &str| json!({"bytes": null, "observed_at": null, "reason": reason});
    let all = show(&app, LIST, SERVING_IP).await;
    assert_eq!(
        names(&all["data"], "slug"),
        ["a-shop", "b-secret", "c-blog", "d-cache", "e-older"]
    );
    let expected = [
        json!({"bytes": 73_400_320, "observed_at": at, "reason": null}),
        unknown("unavailable"),
        unknown("pending"),
        unknown("not_told"),
        unknown("unavailable"),
    ];
    for (row, size) in all["data"].as_array().unwrap().iter().zip(expected) {
        assert_eq!(row["size"], size, "{}", row["slug"]);
        crate::api::insights::tests::assert_fits("DatabaseSize", &row["size"]);
    }

    let refused = app.get(LIST).with_ip(READER_IP).await;
    refused.assert_status(403);
    grant("database-1").await;
    let mut path = format!("{LIST}?limit=1");
    let mut found = Vec::new();
    loop {
        let page = show(&app, &path, READER_IP).await;
        assert!(!page.to_string().contains("secret"), "{page}");
        found.extend(names(&page["data"], "slug"));
        let Some(cursor) = page["meta"]["next_cursor"].as_str() else {
            break;
        };
        path = format!("{LIST}?limit=1&cursor={cursor}");
    }
    assert_eq!(found, ["a-shop", "c-blog", "d-cache"]);
    // A server that the reader does not reach is none to it.
    for (server, status) in [("main", 200), ("secret-server", 404), ("no-server", 404)] {
        let response = app
            .get(format!("{LIST}?server={server}"))
            .with_ip(READER_IP)
            .await;
        response.assert_status(status);
    }
    let over_mcp = tool(&app, "database-list", json!({"server": "main"})).await;
    assert_eq!(over_mcp["data"][0]["size"]["bytes"], 73_400_320);
}

/// Without an answer of the Metrics node the read is there and says why, also while that node's agent does not know the question.
#[laravel::test(app = testing_routes)]
async fn the_database_servers_are_unavailable_while_the_agent_does_not_know_the_question(
    app: Application,
) {
    let month = format!("{PATH}?period=30d");
    let expect = async |reason: &str| {
        let shown = show(&app, &month, SERVING_IP).await["data"].clone();
        crate::api::insights::tests::assert_fits("InsightsDatabases", &shown);
        let gap = json!({"status": "unavailable", "reason": reason, "observed_at": null});
        assert_eq!(shown["sources"]["metrics"], gap);
        assert_eq!(
            shown["series"][0]["current"]["values"],
            json!(vec![Value::Null; 30])
        );
        let unread = json!({"found": [], "more": false, "reasons": [Reason::Unavailable]});
        assert_eq!((&shown["servers"], &shown["databases"]), (&unread, &unread));
    };
    seed_node(&app, NODE, NODE_IP).await;
    add("main", NODE, "pgsql", &["shop"]).await;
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
    let shown = show(&app, &month, SERVING_IP).await;
    assert_eq!(shown["data"]["sources"]["metrics"]["status"], "available");
    let over_mcp = tool(&app, "insights-databases", json!({"period": "30d"})).await;
    assert_eq!(over_mcp["data"]["databases"]["found"][0]["name"], "shop");

    for query in ["", "?period=1h", "?period=24h&server=main"] {
        app.get(format!("{PATH}{query}")).await.assert_status(422);
    }
    seed_node(&app, READER, READER_IP).await;
    let refused = app.get(&month).with_ip(READER_IP).await;
    refused.assert_status(403);
    // One who reaches no server asks for nothing and misses nothing.
    seed_node(&app, "app", Ipv4Addr::new(10, 44, 0, 14)).await;
    grant("app").await;
    let nothing = show(&app, &month, READER_IP).await["data"].clone();
    let empty = json!({"found": [], "more": false, "reasons": []});
    assert_eq!(
        (&nothing["series"], &nothing["servers"]),
        (&json!([]), &empty)
    );
    assert_eq!(nothing["databases"], empty);
    assert_eq!(nothing["sources"]["metrics"]["status"], "available");
}

/// A server and a database that take the place of deleted ones get no number of these, by the name, the node or the ID. A reader of the
/// new node alone could not know of them either.
#[laravel::test(app = testing_routes)]
async fn a_replacement_inherits_no_measurement(app: Application) {
    seed_metrics_node(&app).await;
    place_metrics().await;
    for (host, node) in [(12, "database-1"), (14, "database-2")] {
        seed_node(&app, node, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    seed_node(&app, READER, READER_IP).await;
    grant("database-2").await;
    let mut known = BTreeSet::new();
    let (mut servers, mut databases) = (BTreeSet::new(), BTreeSet::new());
    for node in ["database-1", "database-2", "database-2"] {
        let (server, own) = add("main", node, "pgsql", &["shop", "blog"]).await;
        assert!(servers.insert(server), "server {server} was another one");
        for id in &own {
            assert!(databases.insert(*id), "database {id} was another one");
        }
        // The node still reports what it read of the ones before.
        let sizes = known.iter().map(|id: &i64| {
            let size = json!({"bytes": 777, "observed_at": "2026-12-30T10:12:00Z"});
            (id.to_string(), size)
        });
        report(&app, node, Some(Value::Object(sizes.collect()))).await;
        let list = show(&app, LIST, SERVING_IP).await;
        for row in list["data"].as_array().unwrap() {
            assert_eq!(row["size"]["reason"], "pending", "{row}");
        }
        known.extend(own.iter().copied());
        if node == "database-2" {
            show(&app, &format!("{PATH}?period=30d"), READER_IP).await;
            let asked = state(&app).await.bus.agent().unwrap().runs().pop().unwrap();
            let query: Query = serde_json::from_value(asked.params.clone()).unwrap();
            let asked: Vec<_> = query.servers.iter().map(|one| one.id).collect();
            assert_eq!(asked, [server]);
        }
        // The newest one of each goes, as a destroy or the end of the server takes it.
        ddb::delete_database(own[1]).await.unwrap();
        ddb::delete_server(server).await.unwrap();
    }
}

/// The list that has the sizes names no login, whoever asks and however. What is beside them stays.
#[laravel::test(app = testing_routes)]
async fn the_list_of_databases_names_no_login(app: Application) {
    seed_node(&app, "database-1", Ipv4Addr::new(10, 44, 0, 12)).await;
    seed_node(&app, READER, READER_IP).await;
    grant("database-1").await;
    let (_, ids) = add("main", "database-1", "pgsql", &["shop"]).await;
    db::sql("UPDATE database_connections SET username = 'synthetic_owner_marker'")
        .unwrap()
        .update()
        .await
        .unwrap();
    for user in ["synthetic_reader_marker", "synthetic_writer_marker"] {
        let user = ddb::User {
            username: user.into(),
            password: db::encrypt("synthetic_password_marker".to_owned())
                .await
                .unwrap(),
            read_only: true,
            replication: false,
            created_at: Utc::now(),
        };
        ddb::upsert_user(ids[0], &user).await.unwrap();
    }
    let size = json!({"bytes": 4096, "observed_at": "2026-12-30T10:12:00Z"});
    let sizes = [(ids[0].to_string(), size)].into_iter().collect();
    report(&app, "database-1", Some(Value::Object(sizes))).await;
    let over_http = show(&app, LIST, SERVING_IP).await;
    let of_reader = show(&app, LIST, READER_IP).await;
    let over_mcp = tool(&app, "database-list", json!({})).await;
    for answer in [over_http, of_reader, over_mcp] {
        let text = answer.to_string();
        assert!(!text.contains("marker"), "{text}");
        let row = &answer["data"][0];
        assert_eq!(
            (&row["slug"], &row["users_count"]),
            (&json!("shop"), &json!(2))
        );
        assert_eq!(
            (&row["size"]["bytes"], &row["has_password"]),
            (&json!(4096), &json!(true))
        );
        for name in ["username", "users", "password"] {
            assert!(row.get(name).is_none(), "{name}");
        }
        crate::api::insights::tests::assert_fits("DatabaseListed", row);
    }
    // Who asks for one database by its name still gets its logins.
    let one = show(&app, &format!("{LIST}/shop"), SERVING_IP).await;
    assert_eq!(one["data"]["username"], "synthetic_owner_marker");
}
