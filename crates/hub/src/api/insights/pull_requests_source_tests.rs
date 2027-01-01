//! Whose numbers an answer has, since when they are known, and what the observer met on GitHub: from its reads to the answer.

use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::{Method, StatusCode};
use laravel::http::client::{self, FakeResponse, Request};
use orbit_hub_projects::github::{pull_requests::observe::PrObserver, read_cache::ReadCache};
use orbit_hub_test_support::github::{TEST_KEY, store_app_with_secret};

use super::*;
use crate::api::tests::call;

/// Puts an Instance of Project `id` on `node`, through which a reader can reach it.
async fn place(id: i64, node: &str) {
    db::sql(
        "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
         VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), 'dev', 'active', ?3, ?3)",
    )
    .unwrap()
    .bind(id)
    .bind(node)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// A Project gets another repository, in every way that it can read that one. Who reaches it then learns nothing of the first.
#[laravel::test(app = crate::app::testing)]
async fn a_replaced_repository_leaves_nothing_behind(app: Application) {
    let s = state(&app).await;
    db::extensions::set("tasks", true).await.unwrap();
    let now = Utc::now();
    let ago = |minutes| now - TimeDelta::minutes(minutes);
    node(READER, READER_IP).await;
    node("app", Ipv4Addr::new(10, 44, 0, 14)).await;
    db::access::add_grant(READER, "app", now).await.unwrap();

    // `gone` is one whose access GitHub had ended before.
    for (slug, access, gone) in [
        ("first", "gh_cli", false),
        ("second", "github_app", false),
        ("third", "github_app", true),
    ] {
        let id = project(slug, None).await;
        connect(id, ago(100_000), Some(ago(7))).await;
        for number in 1..=3 {
            pull(id, number, ago(50), Now::Merged(ago(10))).await;
            task(id, number, ago(10), [20, 5, 15]).await;
        }
        pull(id, 9, ago(40), Now::Open).await;
        if gone {
            db::pull_requests::purge_project(id).await.unwrap();
        }

        let body = json!({"repository_url": "https://github.com/acme/other-".to_owned() + slug, "source_access": access});
        let (status, answer) = call(
            &s,
            Method::PATCH,
            &format!("/api/v1/projects/{slug}"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        place(id, "app").await;

        let data = seen(&app, &format!("period=24h&project={slug}")).await;
        let told = data.to_string();
        assert!(!told.contains(&format!("acme/{slug}")), "{told}");
        let never = json!({"status": "unavailable", "reason": "unavailable", "observed_at": null});
        if access == "gh_cli" {
            // The App does not read it, so it is no connected repository.
            assert_eq!(data["series"], json!([]), "{slug}");
            assert_eq!(data["projects"]["found"], json!([]), "{slug}");
            assert_eq!(data["task_medians"], Value::Null, "{slug}");
            continue;
        }
        assert_eq!(data["sources"]["github"], never, "{slug}");
        let found = &data["projects"]["found"][0];
        assert_eq!(found["repository"], format!("acme/other-{slug}"));
        assert_eq!(found["github"], never, "{slug}");
        for one in data["series"].as_array().unwrap() {
            for window in ["current", "previous"] {
                assert_eq!(one[window]["value"], Value::Null, "{slug} {one}");
                assert_eq!(one[window]["reasons"], json!(["unavailable"]), "{slug}");
            }
        }
        assert_eq!(medians(&data, "current"), [(); 3].map(|()| Value::Null));
    }
}

/// Reads `slug` for somebody with Hub access.
async fn told(app: &Application, slug: &str) -> Value {
    let response = app.get(format!("{PATH}?period=24h&project={slug}")).await;
    response.assert_ok();
    let data = response.json()["data"].clone();
    assert_fits("InsightsPullRequests", &data);
    data
}

fn read_of(project_id: i64, repository: &str, at: DateTime<Utc>) -> db::pull_requests::PrSource {
    db::pull_requests::PrSource {
        project_id,
        installation_id: 1,
        repository_id: if repository == "acme/shop" {
            1000 + project_id
        } else {
            7
        },
        repository: repository.into(),
        state: db::pull_requests::SourceState::Current,
        retry_after: None,
        last_reconciled_at: Some(at),
        degraded_reason: None,
        updated_at: at,
    }
}

/// What a read that began before the change brings of the first repository is dropped, whatever it met. A merge in the second one
/// ends a task of the first when the numbers are the same, and its times are in no median of the second.
#[laravel::test(app = crate::app::testing)]
async fn a_late_read_brings_no_replaced_repository_back(app: Application) {
    use db::pull_requests::{mark_rate_limited, refused, upsert_source};

    let s = state(&app).await;
    db::extensions::set("tasks", true).await.unwrap();
    let now = Utc::now();
    let ago = |minutes| now - TimeDelta::minutes(minutes);
    let (first, second) = ("github.com/acme/shop", "github.com/acme/new");
    let shop = project("shop", None).await;
    connect(shop, ago(100_000), Some(ago(7))).await;
    let change = async |body: Value| {
        let (status, answer) = call(&s, Method::PATCH, "/api/v1/projects/shop", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    };
    change(json!({"repository_url": "https://github.com/acme/new"})).await;

    let before = told(&app, "shop").await;
    let old = read_of(shop, "acme/shop", now);
    assert!(!upsert_source(&old, first).await.unwrap());
    let until = now + TimeDelta::hours(1);
    mark_rate_limited(shop, first, until, now).await.unwrap();
    assert_eq!(refused(shop, first).await.unwrap(), 0);
    let after = told(&app, "shop").await;
    for part in ["projects", "series", "task_medians"] {
        assert_eq!(after[part], before[part], "{part}");
    }
    assert_eq!(after["sources"]["github"], before["sources"]["github"]);

    // Now the second one is read, and number 5 is merged there. The task had published number 5 of the first.
    assert!(
        upsert_source(&read_of(shop, "acme/new", ago(30)), second)
            .await
            .unwrap()
    );
    assert!(
        upsert_source(&read_of(shop, "acme/new", now), second)
            .await
            .unwrap()
    );
    task(shop, 5, ago(2), [20, 5, 15]).await;
    db::sql("UPDATE task_publications SET pull_request = replace(pull_request, 'acme/shop', 'Acme/Shop')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    task(shop, 6, ago(1), [1, 2, 3]).await;
    db::sql(
        "UPDATE task_publications SET pull_request = replace(pull_request, 'acme/shop', 'Acme/new')
         WHERE task_id = (SELECT max(id) FROM tasks)",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let data = told(&app, "shop").await;
    let minutes = [1, 2, 3].map(|one: i64| json!((one * 60_000) as f64));
    assert_eq!(medians(&data, "current"), minutes);
    assert_eq!(data["projects"]["found"][0]["repository"], "acme/new");

    // GitHub renamed it, and the Project follows. That is the same repository with the same past.
    assert!(
        upsert_source(&read_of(shop, "acme/newer", now), second)
            .await
            .unwrap()
    );
    let renamed = told(&app, "shop").await;
    change(json!({"repository_url": "https://github.com/acme/newer"})).await;
    let followed = told(&app, "shop").await;
    assert_eq!(followed["series"], renamed["series"]);
    assert_eq!(followed["projects"], renamed["projects"]);
    // So is the task that published there under the former name.
    assert_eq!(medians(&renamed, "current"), minutes);
    assert_eq!(medians(&followed, "current"), minutes);
    assert_eq!(
        minutes,
        [60_000.0, 120_000.0, 180_000.0].map(|one| json!(one))
    );

    // What happens while the App does not read it is not known when it does again.
    change(json!({"source_access": "gh_cli"})).await;
    change(json!({"source_access": "github_app"})).await;
    assert!(
        upsert_source(
            &read_of(shop, "acme/newer", Utc::now()),
            "github.com/acme/newer"
        )
        .await
        .unwrap()
    );
    let again = told(&app, "shop").await;
    let merged = &series(&again, "pull_requests", "merged")["current"];
    assert_eq!(merged["reasons"], json!(["not_connected"]));
    assert!(
        numbers(merged)[..22].iter().all(Option::is_none),
        "{merged}"
    );
}

/// A link names the repository that had the name when the task published it. GitHub gives a name that became free to another one,
/// which can have a pull request with the same number.
#[laravel::test(app = crate::app::testing)]
async fn a_link_counts_for_the_repository_that_had_its_name_then(app: Application) {
    use db::pull_requests::{PrSource, purge_project, upsert_source};

    let s = state(&app).await;
    db::extensions::set("tasks", true).await.unwrap();
    let now = Utc::now();
    let ago = |minutes| now - TimeDelta::minutes(minutes);
    let shop = project("shop", None).await;
    let follow = async |name: &str| {
        let body = json!({"repository_url": format!("https://github.com/acme/{name}")});
        let (status, answer) = call(&s, Method::PATCH, "/api/v1/projects/shop", Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    };
    // What GitHub answers at `at` for the name that the Project has, `named`.
    let sync = async |named: &str, name: &str, repository_id, at| {
        let source = PrSource {
            repository_id,
            ..read_of(shop, &format!("acme/{name}"), at)
        };
        let named = format!("github.com/acme/{named}");
        assert!(upsert_source(&source, &named).await.unwrap());
    };
    let shown = async || medians(&told(&app, "shop").await, "current");
    let minutes = |all: [i64; 3]| all.map(|one| json!((one * 60_000) as f64));
    let none = [(); 3].map(|()| Value::Null);

    // Renamed twice, and the Project follows each time. The task published under the first name.
    sync("shop", "shop", 7, ago(300)).await;
    task(shop, 5, ago(200), [3, 4, 5]).await;
    for (named, name, at) in [("shop", "second", 190), ("second", "third", 180)] {
        sync(named, name, 7, ago(at)).await;
        assert_eq!(shown().await, minutes([3, 4, 5]), "{name}");
        follow(name).await;
        assert_eq!(shown().await, minutes([3, 4, 5]), "{name}");
    }

    // GitHub takes the access away and gives it back. What a task published before, and merged since, is of this repository.
    purge_project(shop).await.unwrap();
    sync("third", "third", 7, ago(150)).await;
    assert_eq!(shown().await, none);
    task(shop, 6, ago(140), [200, 6, 7]).await;
    assert_eq!(shown().await, minutes([200, 6, 7]));

    // Another repository has the first name now, and the Project takes that one. Its number 8 ends the task that had published number
    // 8 of the former one under this name. What is published from now on is its own.
    follow("shop").await;
    sync("shop", "shop", 8, ago(100)).await;
    task(shop, 8, ago(90), [8, 8, 8]).await;
    assert_eq!(shown().await, none);
    task(shop, 9, ago(10), [1, 2, 3]).await;
    assert_eq!(shown().await, minutes([1, 2, 3]));

    // Back to the former one. It still has its links under the first name from then, and none of the other's.
    follow("third").await;
    sync("third", "third", 7, ago(8)).await;
    assert_eq!(shown().await, none);
    task(shop, 10, ago(5), [200, 1, 1]).await;
    task(shop, 11, ago(5), [1, 1, 1]).await;
    assert_eq!(shown().await, minutes([200, 1, 1]));
}

/// Takes a new database back to before the migration that the next test is about.
const UNDO: &[&str] = &[
    "DROP INDEX pull_requests_opened",
    "DROP INDEX pull_requests_ended",
    "DROP TABLE pr_unread",
    "DROP TABLE pr_source_names",
    "ALTER TABLE pr_sources DROP COLUMN connected_at",
    "ALTER TABLE pr_sources DROP COLUMN withheld",
    "DELETE FROM migrations WHERE migration = '2027_01_01_130000_pull_requests_over_time'",
];

/// A Hub from before it recorded since when it reads a repository. Nobody connected this one before the day before yesterday: the
/// Project and some of its pull requests are older, and the oldest read on record is from then.
#[laravel::test(app = crate::app::testing)]
async fn an_upgrade_makes_no_connection_earlier_than_its_first_known_read(app: Application) {
    state(&app).await;
    for undo in UNDO {
        db::sql(undo).unwrap().statement().await.unwrap();
    }
    db::extensions::set("tasks", true).await.unwrap();
    let first = at("2026-12-28T09:00:00Z");
    let day = |text: &str| at(&format!("2026-12-{text}Z"));
    // One with a few pull requests that ended, and one with more than a sync reads.
    let (few, many) = (project("few", None).await, project("many", None).await);
    for (id, older) in [(few, 3), (many, 45)] {
        db::sql(
                "INSERT INTO pr_sources (project_id, installation_id, repository_id, repository, state, last_reconciled_at, updated_at)
                 SELECT id, 1, 1000 + id, 'acme/' || slug, 'current', ?2, ?2 FROM projects WHERE id = ?1",
            )
            .unwrap()
            .bind(id)
            .bind(db::ts(end()))
            .statement()
            .await
            .unwrap();
        for number in 1..=older {
            let merged = day("27T00:00:00") - TimeDelta::hours(number);
            pull(
                id,
                number,
                merged - TimeDelta::hours(3),
                Now::Merged(merged),
            )
            .await;
            task(id, number, merged, [60, 60, 60]).await;
        }
        pull(id, 100, day("02T00:00:00"), Now::Open).await;
        pull(id, 101, day("29T01:00:00"), Now::Merged(day("29T02:00:00"))).await;
        task(id, 101, day("29T02:00:00"), [10, 20, 30]).await;
        db::sql(
            "UPDATE pull_requests SET synced_at = iif(number = 1, ?2, ?3) WHERE project_id = ?1",
        )
        .unwrap()
        .bind(id)
        .bind(db::ts(first))
        .bind(db::ts(end()))
        .statement()
        .await
        .unwrap();
    }
    crate::app::migrate().await.unwrap();

    for id in [few, many] {
        let data = answered(&[id], Period::Month, end()).await;
        // The 28th is bucket 27 of the 30 days from the 1st.
        for group in ["opened", "merged"] {
            let one = series(&data, "pull_requests", group);
            let values = numbers(&one["current"]);
            assert_eq!(values[..27], [None; 27], "{id} {group}");
            assert_eq!(values[27..], [0.0, 1.0, 0.0].map(Some), "{id} {group}");
            assert_eq!(one["current"]["value"], 1.0, "{id} {group}");
            assert_eq!(one["current"]["reasons"], json!(["not_connected"]));
            assert_eq!(one["previous"]["value"], Value::Null);
            assert_eq!(one["change"], Value::Null);
        }
        let p95 = &series(&data, "open_to_merge_seconds", "p95")["current"];
        assert_eq!(p95["value"], 3600.0, "{id}");
        let open = &series(&data, "open_pull_requests", "open")["current"];
        assert_eq!(
            (&open["value"], &open["coverage"]),
            (&json!(1.0), &json!("complete"))
        );
        let minutes = [10, 20, 30].map(|one: i64| json!((one * 60_000) as f64));
        assert_eq!(medians(&data, "current"), minutes, "{id}");
        assert_eq!(medians(&data, "previous"), [(); 3].map(|()| Value::Null));
        // Within the week the connection is a part of it too, and the last day is complete.
        let day = answered(&[id], Period::Day, end()).await;
        let merged = series(&day, "pull_requests", "merged");
        assert_eq!(merged["current"]["coverage"], "complete", "{id}");
        assert_eq!(merged["previous"]["value"], 1.0, "{id}");
    }
}

/// `acme/shop` as GitHub shows it to the observer.
#[derive(Default)]
struct Upstream {
    /// The next list answers with a rate limit of five minutes.
    limited: bool,
    /// Open pull requests, and those that ended, each as GitHub has it.
    open: Vec<Value>,
    ended: Vec<Value>,
    /// The place of one that ended which GitHub leaves out of its list, with an error about it.
    withheld: Option<usize>,
}

/// The observer, GitHub and a clock that only the test moves.
struct Watch {
    observer: PrObserver,
    cache: ReadCache,
    upstream: Arc<Mutex<Upstream>>,
    now: Arc<Mutex<DateTime<Utc>>>,
    _http: Box<dyn std::any::Any>,
}

fn node_of(number: i64, opened: DateTime<Utc>, merged: Option<DateTime<Utc>>) -> Value {
    let merged = merged.map(github);
    json!({
        "id": format!("PR_{number}"), "number": number, "title": "synthetic-title",
        "state": if merged.is_some() { "MERGED" } else { "OPEN" },
        "url": format!("https://github.com/acme/shop/pull/{number}"), "headRefName": "b", "headRefOid": "abc",
        "baseRefName": "main", "createdAt": github(opened), "updatedAt": merged.clone().unwrap_or_else(|| github(opened)),
        "mergedAt": merged, "closedAt": merged, "isInMergeQueue": false, "mergeQueueEntry": null,
    })
}

impl Watch {
    async fn start() -> Self {
        store_app_with_secret(TEST_KEY, None).await;
        let upstream = Arc::new(Mutex::new(Upstream::default()));
        let shared = Arc::clone(&upstream);
        let http = client::fake()
            .with("api.github.com/repos/acme/shop/installation", |_: &Request| {
                FakeResponse::default().json(json!({"id": 42}))
            })
            .with("api.github.com/app/installations/42/access_tokens", |req: &Request| {
                let asked: Value = serde_json::from_slice(req.body()).unwrap();
                FakeResponse::default().status(201).json(json!({
                    "token": "ghs_synthetic", "permissions": asked["permissions"],
                    "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
                }))
            })
            .with("api.github.com/graphql", move |req: &Request| {
                let asked: Value = serde_json::from_slice(req.body()).unwrap();
                let mut upstream = shared.lock().unwrap();
                if std::mem::take(&mut upstream.limited) {
                    return FakeResponse::default().header("retry-after", "300").json(
                        json!({"errors": [{"type": "RATE_LIMITED", "message": "API rate limit exceeded"}]}),
                    );
                }
                let open = asked["variables"]["states"][0] == "OPEN";
                let mut nodes = if open { upstream.open.clone() } else { upstream.ended.clone() };
                let mut errors = json!([]);
                if let Some(at) = upstream.withheld.filter(|_| !open) {
                    nodes[at] = Value::Null;
                    errors = json!([{
                        "type": "FORBIDDEN", "message": "refused for ghs_SyntheticQueueToken1234567890abcd",
                        "path": ["repository", "pullRequests", "nodes", at, "isInMergeQueue"],
                    }]);
                }
                let mut answer = json!({"data": {"repository": {
                    "databaseId": 500, "nameWithOwner": "acme/shop",
                    "pullRequests": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": nodes},
                }}});
                if errors != json!([]) {
                    answer["errors"] = errors;
                }
                FakeResponse::default().json(answer)
            })
            .prevent_stray_requests();
        let now = Arc::new(Mutex::new(super::super::whole_second(Utc::now())));
        let told = Arc::clone(&now);
        let clock = Arc::new(move || *told.lock().unwrap());
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .set_clock(clock.clone());
        Self {
            observer: PrObserver::new(clock),
            cache: ReadCache::default(),
            upstream,
            now,
            _http: Box::new(http),
        }
    }

    fn upstream(&self) -> MutexGuard<'_, Upstream> {
        self.upstream.lock().unwrap()
    }

    fn now(&self) -> DateTime<Utc> {
        *self.now.lock().unwrap()
    }

    fn pass(&self, span: TimeDelta) {
        *self.now.lock().unwrap() += span;
    }

    /// One safety sync, and what the endpoint says of `project` then.
    async fn sync(&self, project: i64) -> Value {
        self.observer.refresh_all();
        self.observer
            .drain_once("https://api.github.com", &self.cache)
            .await;
        self.pass(TimeDelta::seconds(5));
        answered(&[project], Period::Day, self.now()).await
    }
}

/// The first read of a repository can meet GitHub's limit before anything of it is stored.
#[laravel::test(app = crate::app::testing)]
async fn a_limit_on_the_first_read_is_told_until_it_ends(app: Application) {
    state(&app).await;
    let shop = project("shop", None).await;
    let watch = Watch::start().await;
    let opened = watch.now() - TimeDelta::hours(30);
    watch.upstream().open = vec![node_of(1, opened, None)];
    watch.upstream().ended = vec![node_of(2, opened, Some(watch.now() - TimeDelta::hours(2)))];
    watch.upstream().limited = true;

    let limited = json!({"status": "unavailable", "reason": "rate_limited", "observed_at": null});
    // The second sync comes within the pause and asks GitHub nothing.
    for _ in 0..2 {
        let data = watch.sync(shop).await;
        assert_eq!(data["sources"]["github"], limited);
        assert_eq!(data["projects"]["found"][0]["github"], limited);
        for one in data["series"].as_array().unwrap() {
            assert_eq!(one["current"]["value"], Value::Null, "{one}");
            assert_eq!(one["current"]["reasons"], json!(["rate_limited"]), "{one}");
        }
    }

    watch.pass(TimeDelta::minutes(6));
    let read = watch.now();
    let data = watch.sync(shop).await;
    let told = json!({"status": "available", "reason": null, "observed_at": read});
    assert_eq!(data["sources"]["github"], told);
    // It is connected since this read, and not since the one that was limited.
    let open = &series(&data, "open_pull_requests", "open")["current"];
    assert_eq!(open["value"], 1.0);
    assert!(numbers(open)[..22].iter().all(Option::is_none), "{open}");
    let merged = series(&data, "pull_requests", "merged");
    assert!(
        numbers(&merged["current"])[..22]
            .iter()
            .all(Option::is_none),
        "{merged}"
    );
    assert_eq!(merged["current"]["reasons"], json!(["not_connected"]));
    assert_eq!(merged["previous"]["value"], Value::Null);
}

/// GitHub answers the list of ended pull requests and leaves one out. That is no complete read.
#[laravel::test(app = crate::app::testing)]
async fn a_pull_request_left_out_of_the_ended_ones_makes_a_read_incomplete(app: Application) {
    state(&app).await;
    let shop = project("shop", None).await;
    let watch = Watch::start().await;
    let opened = watch.now() - TimeDelta::hours(1);
    watch.upstream().open = vec![node_of(1, opened, None), node_of(2, opened, None)];
    let good = watch.now();
    let data = watch.sync(shop).await;
    let available = |at| json!({"status": "available", "reason": null, "observed_at": at});
    assert_eq!(data["sources"]["github"], available(good));

    // 3 was opened and merged since, and only GitHub knows.
    watch.pass(TimeDelta::minutes(4));
    let merged = Some(watch.now() - TimeDelta::minutes(1));
    watch.upstream().ended = vec![
        node_of(3, watch.now() - TimeDelta::minutes(2), merged),
        node_of(4, opened, Some(opened + TimeDelta::minutes(5))),
    ];
    watch.upstream().withheld = Some(0);
    for _ in 0..2 {
        let data = watch.sync(shop).await;
        let told = json!({"status": "partial", "reason": "refused", "observed_at": good});
        assert_eq!(data["sources"]["github"], told);
        assert_eq!(data["projects"]["found"][0]["github"], told);
        for group in ["opened", "merged"] {
            let all = &series(&data, "pull_requests", group)["current"];
            assert_ne!(all["coverage"], "complete", "{group}");
            let reasons = all["reasons"].as_array().unwrap();
            assert!(reasons.contains(&json!("refused")), "{group} {all}");
        }
        let open = &series(&data, "open_pull_requests", "open")["current"]["value"];
        assert_eq!(open, 2.0);
        assert!(!data.to_string().contains("ghs_"));
        // A later look at the open ones alone finds them all, and says nothing of those that ended.
        db::pull_requests::set_merge_queue_error(shop, None, None)
            .await
            .unwrap();
        let data = answered(&[shop], Period::Day, watch.now()).await;
        assert_eq!(data["sources"]["github"], told);
    }

    watch.upstream().withheld = None;
    let read = watch.now();
    let data = watch.sync(shop).await;
    assert_eq!(data["sources"]["github"], available(read));
    let merged = &series(&data, "pull_requests", "merged")["current"];
    assert_eq!(merged["value"], 1.0);
    assert!(!merged["reasons"].to_string().contains("refused"));
}
