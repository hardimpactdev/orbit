//! The numbers against pull requests made for them, who gets which, and what is said when GitHub kept something from the Hub.

use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use laravel::Application;
use orbit_extension::dashboard::Period;
use serde_json::{Value, json};

use super::{DateTime, TimeDelta, Utc, read};
use crate::{
    api::{
        insights::tests::assert_fits,
        tests::{HubRequests, state},
    },
    db,
};

#[path = "pull_requests_source_tests.rs"]
mod source;

const PATH: &str = "/api/v1/insights/pull-requests";
const READER: &str = "reader";
const READER_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 20);

fn at(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// Ten in the morning of a day, and some: the last bucket of each period has only begun.
fn end() -> DateTime<Utc> {
    at("2026-12-30T10:42:05Z")
}

/// Adds the Project `slug` with a repository, on `node` if any.
async fn project(slug: &str, node: Option<&str>) -> i64 {
    db::sql(
        "INSERT INTO projects (name, slug, code, type, source_access, repository_identity, node, created_at, updated_at)
         VALUES (upper(?1), ?1, (SELECT char(65 + count(*) / 676, 65 + count(*) / 26 % 26, 65 + count(*) % 26) FROM projects),
                 'laravel-app', 'github_app', 'github.com/acme/' || ?1,
                 (SELECT id FROM nodes WHERE name = ?2), ?3, ?3) RETURNING id",
    )
    .unwrap()
    .bind(slug)
    .bind(node)
    .bind(db::ts(at("2026-01-01T00:00:00Z")))
    .scalar()
    .await
    .unwrap()
    .unwrap()
}

/// Has the repository of Project `id` connected `since` and read completely at `last`.
async fn connect(id: i64, since: DateTime<Utc>, last: Option<DateTime<Utc>>) {
    db::sql(
        "INSERT INTO pr_sources (project_id, installation_id, repository_id, repository, state, last_reconciled_at,
                                 connected_at, updated_at)
         VALUES (?1, 1, 1000 + ?1, (SELECT 'acme/' || slug FROM projects WHERE id = ?1), 'current', ?2, ?3, ?4)",
    )
    .unwrap()
    .bind(id)
    .bind(last.map(db::ts))
    .bind(db::ts(since))
    .bind(db::ts(last.unwrap_or(since)))
    .statement()
    .await
    .unwrap();
    db::sql(
        "INSERT INTO pr_source_names (project_id, name, since, repository_id)
         SELECT project_id, repository, connected_at, repository_id FROM pr_sources WHERE project_id = ?1",
    )
    .unwrap()
    .bind(id)
    .statement()
    .await
    .unwrap();
}

/// A connected Project whose repository was there long before and was just read.
async fn connected(slug: &str, now: DateTime<Utc>) -> i64 {
    let id = project(slug, None).await;
    connect(id, at("2026-06-01T00:00:00Z"), Some(now)).await;
    id
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Now {
    Open,
    Closed(DateTime<Utc>),
    Merged(DateTime<Utc>),
}

/// As GitHub writes it.
fn github(time: DateTime<Utc>) -> String {
    time.format("%FT%TZ").to_string()
}

/// Adds pull request `number`. Every second one is a draft, and every third one is a bot's.
async fn pull(project: i64, number: i64, opened: DateTime<Utc>, now: Now) {
    let (state, ended, merged) = match now {
        Now::Open => ("open", None, None),
        Now::Closed(at) => ("closed", Some(at), None),
        Now::Merged(at) => ("merged", Some(at), Some(at)),
    };
    db::sql(
        "INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, is_draft, author_json,
                                    head_branch, head_sha, base_branch, created_at, updated_at, merged_at, closed_at,
                                    synced_at, row_hash)
         VALUES (?1, 1000 + ?1, ?2, 'acme/shop', 'synthetic-title', 'https://github.com/acme/shop/pull/' || ?2, ?3, ?2 % 2,
                 iif(?2 % 3 = 0, '{\"login\":\"renovate[bot]\",\"is_bot\":true}', NULL), 'b', 'abc', 'main', ?4,
                 coalesce(?5, ?4), ?6, ?5, ?7, 'h')",
    )
    .unwrap()
    .bind(project)
    .bind(number)
    .bind(state)
    .bind(github(opened))
    .bind(ended.map(github))
    .bind(merged.map(github))
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// The answer about `projects` for somebody with Hub access, as the wire has it.
async fn answer(app: &Application, projects: &[i64], period: Period, now: DateTime<Utc>) -> Value {
    state(app).await;
    answered(projects, period, now).await
}

/// [`answer`] of the Hub that is running.
async fn answered(projects: &[i64], period: Period, now: DateTime<Utc>) -> Value {
    let host = laravel::resolve::<dyn orbit_extension::Host>()
        .await
        .unwrap();
    let data = read(&*host, true, projects, period, now).await.unwrap();
    let data = serde_json::to_value(data).unwrap();
    assert_fits("InsightsPullRequests", &data);
    data
}

fn series<'a>(data: &'a Value, metric: &str, group: &str) -> &'a Value {
    let all = data["series"].as_array().unwrap();
    let found = all
        .iter()
        .find(|one| one["metric"] == metric && one["group"] == group);
    found.unwrap_or_else(|| panic!("no {metric} {group}"))
}

fn numbers(span: &Value) -> Vec<Option<f64>> {
    let values = span["values"].as_array().unwrap();
    values.iter().map(Value::as_f64).collect()
}

/// `count` numbers that are zero but at the named places.
fn zeros(count: usize, but: &[(usize, f64)]) -> Vec<Option<f64>> {
    let mut all = vec![Some(0.0); count];
    for (at, value) in but {
        all[*at] = Some(*value);
    }
    all
}

/// The window of a day is from 11:00 to 10:42:05, so bucket 0 is the hour of 11:00 and bucket 23 the one in progress.
#[laravel::test(app = crate::app::testing)]
async fn pull_requests_are_counted_where_they_were_opened_and_merged(app: Application) {
    let shop = connected("shop", end()).await;
    let day = |text: &str| at(&format!("2026-12-{text}Z"));
    for (number, opened, now) in [
        // Opened before the window, merged in it.
        (1, day("20T00:00:00"), Now::Merged(day("29T11:30:00"))),
        // Opened and merged within an hour, a minute before the next one and on its first second.
        (2, day("29T12:00:00"), Now::Merged(day("29T12:59:59"))),
        (3, day("29T12:10:00"), Now::Merged(day("29T13:00:00"))),
        // Closed without merging.
        (4, day("29T11:00:00"), Now::Closed(day("29T20:00:00"))),
        // Opened again: GitHub forgets that it was closed, so it is open all the time.
        (5, day("10T00:00:00"), Now::Open),
        (6, day("30T10:42:04"), Now::Open),
        // In the window before, one of them after the point that this one has come to.
        (7, day("28T12:00:00"), Now::Merged(day("28T12:00:10"))),
        (8, day("29T10:50:00"), Now::Merged(day("29T10:55:00"))),
        // Before both.
        (9, day("01T00:00:00"), Now::Merged(day("02T00:00:00"))),
    ] {
        pull(shop, number, opened, now).await;
    }
    let data = answer(&app, &[shop], Period::Day, end()).await;
    let opened = series(&data, "pull_requests", "opened");
    assert_eq!(
        numbers(&opened["current"]),
        zeros(24, &[(0, 1.0), (1, 2.0), (23, 1.0)])
    );
    assert_eq!(opened["current"]["value"], 4.0);
    assert_eq!(numbers(&opened["previous"]), zeros(24, &[(1, 1.0)]));
    assert_eq!(opened["change"], json!({"difference": 3.0, "ratio": 3.0}));
    let merged = series(&data, "pull_requests", "merged");
    assert_eq!(
        numbers(&merged["current"]),
        zeros(24, &[(0, 1.0), (1, 1.0), (2, 1.0)])
    );
    assert_eq!(merged["previous"]["value"], 1.0);
    assert_eq!(merged["change"], json!({"difference": 2.0, "ratio": 2.0}));
    assert_eq!(merged["estimated"], false);

    let open = series(&data, "open_pull_requests", "open");
    // 1, 4 and 5 are open as the window begins or soon after, 2 and 3 for an hour, and 6 as it ends.
    let mut expected = vec![Some(1.0); 24];
    expected[0] = Some(2.0);
    expected[1] = Some(3.0);
    expected[2..9].fill(Some(2.0));
    expected[23] = Some(2.0);
    assert_eq!(numbers(&open["current"]), expected);
    assert_eq!(open["current"]["value"], 2.0);
    // 1 and 5, and 8 not yet at 10:42:05.
    assert_eq!(numbers(&open["previous"]), vec![Some(2.0); 24]);
    assert_eq!(open["change"], json!({"difference": 0.0, "ratio": 0.0}));

    // 3000, 3599 and 819000 seconds.
    let [p50, p95] = ["p50", "p95"].map(|group| series(&data, "open_to_merge_seconds", group));
    assert_eq!(p50["current"]["value"], 3599.0);
    assert_eq!(p95["current"]["value"], 819_000.0);
    assert_eq!(p50["previous"]["value"], 10.0);
    assert_eq!(
        numbers(&p50["current"])[..4],
        [Some(819_000.0), Some(3599.0), Some(3000.0), None]
    );
    assert_eq!(
        p50["current"]["incomplete"],
        json!([{"first": 3, "last": 23, "coverage": "gap", "reasons": ["no_events"]}])
    );
    let found = &data["projects"]["found"][0];
    for (field, of) in [("opened", opened), ("merged", merged), ("open", open)] {
        for window in ["current", "previous"] {
            assert_eq!(
                found[field][window]["value"], of[window]["value"],
                "{field}"
            );
        }
        assert_eq!(found[field]["change"], of["change"], "{field}");
    }
    assert_eq!(
        (&found["ref"], &found["repository"], &found["path"]),
        (
            &json!({"type": "project", "id": shop}),
            &json!("acme/shop"),
            &json!("/api/v1/pull-requests?project=shop&state=all")
        )
    );
    assert_eq!(
        data["sources"]["github"],
        json!({"status": "available", "reason": null, "observed_at": "2026-12-30T10:42:05Z"})
    );
    assert!(!data.to_string().contains("synthetic-title"));
}

/// Numbers that look random and are the same in every run.
struct Dice(u64);

impl Dice {
    fn roll(&mut self, sides: i64) -> i64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as i64) % sides
    }
}

/// Every number of every period is the one that going through all pull requests gives.
#[laravel::test(app = crate::app::testing)]
async fn every_number_is_what_all_pull_requests_add_up_to(app: Application) {
    let ids = [
        connected("shop", end()).await,
        connected("blog", end()).await,
    ];
    let mut dice = Dice(7);
    let mut all = Vec::new();
    for number in 1..=600 {
        let opened = end() - TimeDelta::seconds(dice.roll(70 * 86_400));
        let took = match dice.roll(3) {
            0 => dice.roll(3600),
            1 => dice.roll(2 * 86_400),
            _ => dice.roll(40 * 86_400),
        };
        let ended = opened + TimeDelta::seconds(took);
        let now = match dice.roll(5) {
            _ if ended >= end() => Now::Open,
            0 => Now::Closed(ended),
            _ => Now::Merged(ended),
        };
        pull(ids[number as usize % 2], number, opened, now).await;
        all.push((opened, now));
    }
    for period in [Period::Day, Period::Week, Period::Month] {
        let data = answer(&app, &ids, period, end()).await;
        for (window, field) in [
            (period.current(end()), "current"),
            (period.previous(end()), "previous"),
        ] {
            let mut spans = window.split(period.bucket());
            spans.push(window);
            for (at, span) in spans.iter().enumerate() {
                let within = |at: DateTime<Utc>| span.start <= at && at < span.end;
                let opened = all.iter().filter(|(opened, _)| within(*opened)).count();
                let open = all.iter().filter(|(opened, now)| {
                    *opened < span.end
                        && match now {
                            Now::Open => true,
                            Now::Closed(at) | Now::Merged(at) => *at >= span.end,
                        }
                });
                let mut times: Vec<i64> = all
                    .iter()
                    .filter_map(|(opened, now)| match now {
                        Now::Merged(at) if within(*at) => Some((*at - *opened).num_seconds()),
                        _ => None,
                    })
                    .collect();
                times.sort_unstable();
                let rank = |share: f64| {
                    let rank = (share * times.len() as f64).ceil() as usize;
                    rank.checked_sub(1).map(|at| times[at] as f64)
                };
                for (metric, group, expected) in [
                    ("pull_requests", "opened", Some(opened as f64)),
                    ("pull_requests", "merged", Some(times.len() as f64)),
                    ("open_pull_requests", "open", Some(open.count() as f64)),
                    ("open_to_merge_seconds", "p50", rank(0.5)),
                    ("open_to_merge_seconds", "p95", rank(0.95)),
                ] {
                    let shown = &series(&data, metric, group)[field];
                    let shown = shown["values"].get(at).unwrap_or(&shown["value"]);
                    assert_eq!(
                        shown.as_f64(),
                        expected,
                        "{period:?} {metric} {group} {field} {at}"
                    );
                }
            }
        }
    }
}

/// Nothing is known from before a repository was connected, also not by the pull requests from then that are still there.
#[laravel::test(app = crate::app::testing)]
async fn a_repository_that_was_connected_later_has_no_numbers_before(app: Application) {
    let shop = project("shop", None).await;
    connect(shop, at("2026-12-20T09:00:00Z"), Some(end())).await;
    let day = |day: u32, hour: u32| at(&format!("2026-12-{day:02}T{hour:02}:00:00Z"));
    pull(shop, 1, day(5, 0), Now::Open).await;
    pull(shop, 2, day(10, 0), Now::Merged(day(12, 0))).await;
    pull(shop, 3, day(20, 1), Now::Merged(day(20, 2))).await;
    pull(shop, 4, day(18, 0), Now::Merged(day(20, 10))).await;
    pull(shop, 5, day(20, 11), Now::Merged(day(21, 11))).await;

    // The 30 days begin with the 1st, so bucket 19 is the day on which it was connected.
    let data = answer(&app, &[shop], Period::Month, end()).await;
    let gap = json!({"first": 0, "last": 18, "coverage": "gap", "reasons": ["not_connected"]});
    let part =
        json!({"first": 19, "last": 19, "coverage": "incomplete", "reasons": ["not_connected"]});
    for (group, here) in [("opened", [1.0, 0.0]), ("merged", [1.0, 1.0])] {
        let one = series(&data, "pull_requests", group);
        let values = numbers(&one["current"]);
        assert_eq!(values[..19], [None; 19], "{group}");
        assert_eq!(values[19..21], here.map(Some), "{group}");
        assert_eq!(values[21..], [Some(0.0); 9], "{group}");
        assert_eq!(one["current"]["value"], here[0] + here[1]);
        assert_eq!(one["current"]["coverage"], "incomplete");
        assert_eq!(one["current"]["incomplete"], json!([gap, part]), "{group}");
        assert_eq!(one["previous"]["value"], Value::Null);
        assert_eq!(one["previous"]["reasons"], json!(["not_connected"]));
        assert_eq!(one["change"], Value::Null);
    }
    // How many are open is known from the day on.
    let open = series(&data, "open_pull_requests", "open");
    assert_eq!(numbers(&open["current"])[..19], [None; 19]);
    assert_eq!(numbers(&open["current"])[19..21], [Some(2.0), Some(1.0)]);
    assert_eq!(open["current"]["incomplete"], json!([gap]));
    assert_eq!(open["current"]["coverage"], "complete");
    let p50 = series(&data, "open_to_merge_seconds", "p50");
    assert_eq!(
        numbers(&p50["current"])[18..21],
        [None, Some(208_800.0), Some(86_400.0)]
    );
    assert_eq!(p50["current"]["incomplete"][0], gap);
    // That nobody can know it is no fault of GitHub.
    assert_eq!(data["sources"]["github"]["status"], "available");

    // Beside one that is known, its part is missing in the sums. What is known stays.
    let blog = connected("blog", end()).await;
    pull(blog, 1, day(3, 0), Now::Merged(day(4, 0))).await;
    let both = answer(&app, &[shop, blog], Period::Month, end()).await;
    let merged = series(&both, "pull_requests", "merged");
    assert_eq!(numbers(&merged["current"])[2..5], [0.0, 1.0, 0.0].map(Some));
    assert_eq!(merged["current"]["value"], 3.0);
    assert_eq!(merged["current"]["coverage"], "incomplete");
    assert_eq!(merged["previous"]["reasons"], json!(["not_connected"]));
    assert_eq!(merged["change"], Value::Null);
    let found = both["projects"]["found"].as_array().unwrap();
    let blog = found.iter().find(|one| one["slug"] == "blog").unwrap();
    assert_eq!(blog["merged"]["current"]["coverage"], "complete");

    // Connected a moment ago: the open ones are known, and no time has passed yet.
    let new = project("new", None).await;
    connect(new, end(), Some(end())).await;
    pull(new, 1, day(3, 0), Now::Open).await;
    let data = answer(&app, &[new], Period::Day, end()).await;
    assert_eq!(
        series(&data, "open_pull_requests", "open")["current"]["value"],
        1.0
    );
    let merged = &series(&data, "pull_requests", "merged")["current"];
    assert_eq!(
        (&merged["value"], &merged["reasons"]),
        (&Value::Null, &json!(["not_connected"]))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn fifty_projects_are_listed_and_all_are_counted(app: Application) {
    let mut ids = Vec::new();
    for at in 0..51 {
        let id = connected(&format!("p{at:02}"), end()).await;
        for number in 0..at {
            let merged = Now::Merged(end() - TimeDelta::minutes(number + 1));
            pull(id, number + 1, end() - TimeDelta::hours(2), merged).await;
        }
        ids.push(id);
        if at == 49 {
            let data = answer(&app, &ids, Period::Day, end()).await;
            assert_eq!(data["projects"]["more"], false);
            assert_eq!(data["projects"]["found"].as_array().unwrap().len(), 50);
        }
    }
    let data = answer(&app, &ids, Period::Day, end()).await;
    let found = data["projects"]["found"].as_array().unwrap();
    assert_eq!((found.len(), &data["projects"]["more"]), (50, &json!(true)));
    let slugs: Vec<_> = found
        .iter()
        .map(|one| one["slug"].as_str().unwrap())
        .collect();
    let expected: Vec<_> = (1..51).rev().map(|at| format!("p{at:02}")).collect();
    assert_eq!(slugs, expected, "the one without any merge is left out");
    let merged = series(&data, "pull_requests", "merged");
    assert_eq!(merged["current"]["value"], f64::from(50 * 51 / 2));
}

/// Reads the list page by page, and counts the pull requests in it.
async fn listed(app: &Application, query: &str) -> Vec<Value> {
    let (mut all, mut cursor) = (Vec::new(), String::new());
    loop {
        let path = format!("/api/v1/pull-requests?limit=100&{query}{cursor}");
        let page = app.get(path).await;
        page.assert_ok();
        let page = page.json()["data"].clone();
        all.extend(page["entries"].as_array().unwrap().iter().cloned());
        let Some(next) = page["nextCursor"].as_str() else {
            return all;
        };
        cursor = format!("&cursor={next}");
    }
}

/// Bots and drafts are in both, and so is what was opened a moment ago or by a clock that is ahead.
#[laravel::test(app = crate::app::testing_mcp)]
async fn the_last_numbers_are_those_of_the_list(app: Application) {
    state(&app).await;
    let now = Utc::now();
    let mut dice = Dice(3);
    for slug in ["shop", "blog", "docs"] {
        let id = connected(slug, now).await;
        for number in 1..=150 {
            let opened = now - TimeDelta::minutes(dice.roll(7 * 1440) - 1);
            let took = TimeDelta::minutes(dice.roll(600));
            if number % 2 == 0 {
                pull(id, number, opened, Now::Open).await;
                continue;
            }
            // Each read has its own end, and none of these is between two of them.
            let merged = (opened + took).min(now - TimeDelta::minutes(1));
            pull(id, number, opened.min(merged), Now::Merged(merged)).await;
        }
    }
    let response = app.get(format!("{PATH}?period=7d")).await;
    response.assert_ok();
    let data = response.json()["data"].clone();
    assert_fits("InsightsPullRequests", &data);
    let open = &series(&data, "open_pull_requests", "open")["current"];
    assert_eq!(listed(&app, "state=open").await.len(), 225);
    assert_eq!(
        (&open["value"], &open["values"][55]),
        (&json!(225.0), &json!(225.0))
    );
    for one in data["projects"]["found"].as_array().unwrap() {
        let slug = one["slug"].as_str().unwrap();
        let entries = listed(&app, &format!("state=open&project={slug}")).await;
        assert_eq!(
            one["open"]["current"]["value"],
            entries.len() as f64,
            "{slug}"
        );
        let [start, end] = ["start", "end"].map(|edge| at(data[edge].as_str().unwrap()));
        let all = listed(&app, &format!("state=all&project={slug}")).await;
        for (field, time) in [("opened", "createdAt"), ("merged", "mergedAt")] {
            let times = all.iter().filter_map(|entry| entry[time].as_str()).map(at);
            let within = times.filter(|time| (start..end).contains(time)).count();
            assert_eq!(
                one[field]["current"]["value"], within as f64,
                "{slug} {field}"
            );
        }

        // One Project alone, by its slug or its ID, has the numbers that the list of all gives it.
        for name in [json!(slug), one["ref"]["id"].clone()] {
            let name = name.to_string().replace('"', "");
            let own = app.get(format!("{PATH}?period=7d&project={name}")).await;
            own.assert_ok();
            let own = own.json()["data"].clone();
            assert_fits("InsightsPullRequests", &own);
            assert_eq!(own["project"], one["ref"]);
            assert_eq!(own["projects"]["found"].as_array().unwrap().len(), 1);
            let merged = &series(&own, "pull_requests", "merged")["current"]["value"];
            assert_eq!(merged, &one["merged"]["current"]["value"]);
        }
    }
    let over_mcp = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                     "params": {"name": "insights-pull-requests", "arguments": {"period": "7d"}}}))
        .await;
    let over_mcp = over_mcp.json();
    let text = over_mcp["result"]["content"][0]["text"].as_str().unwrap();
    let over_mcp: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        over_mcp["data"]["projects"]["found"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    for query in ["", "?period=1h", "?period=24h&projects=shop"] {
        app.get(format!("{PATH}{query}")).await.assert_status(422);
    }
}

/// Two months of 5,000 pull requests each, among as many older ones and as many of another repository.
#[laravel::test(app = crate::app::testing)]
async fn a_month_with_5000_pull_requests_reads_by_index_in_time(app: Application) {
    let now = end();
    let (shop, other) = (connected("shop", now).await, connected("blog", now).await);
    for (project, from) in [(shop, 1), (other, 20_001)] {
        db::sql(
            "WITH RECURSIVE n (i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 14999),
                  times AS (SELECT i, unixepoch(?3) - i * 518 - 1 AS opened, 600 + i * 7919 % 90000 AS took FROM n)
             INSERT INTO pull_requests (project_id, repository_id, number, repository, title, url, state, head_branch, head_sha,
                                        base_branch, created_at, updated_at, merged_at, closed_at, synced_at, row_hash)
             SELECT ?1, 1000 + ?1, ?2 + i, 'acme/shop', 't', 'u', iif(opened + took < unixepoch(?3), 'merged', 'open'), 'b', 'abc',
                    'main', strftime('%FT%TZ', opened, 'unixepoch'), strftime('%FT%TZ', opened, 'unixepoch'),
                    iif(opened + took < unixepoch(?3), strftime('%FT%TZ', opened + took, 'unixepoch'), NULL),
                    iif(opened + took < unixepoch(?3), strftime('%FT%TZ', opened + took, 'unixepoch'), NULL), ?3, 'h'
             FROM times",
        )
        .unwrap()
        .bind(project)
        .bind(from)
        .bind(github(now))
        .statement()
        .await
        .unwrap();
    }
    db::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, merged_at, ended_at, created_at, updated_at)
         SELECT project_id, number, 't', 't', 'completed', replace(replace(merged_at, 'T', ' '), 'Z', '+00:00'),
                replace(replace(merged_at, 'T', ' '), 'Z', '+00:00'), created_at, updated_at
         FROM pull_requests WHERE merged_at IS NOT NULL AND project_id = ?1",
    )
    .unwrap()
    .bind(shop)
    .statement()
    .await
    .unwrap();
    db::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at, pr_enqueued_at)
         SELECT id, json_object('number', number, 'url', 'https://github.com/acme/shop/pull/' || number), created_at, created_at, merged_at FROM tasks",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    db::extensions::set("tasks", true).await.unwrap();

    let log = Arc::new(Mutex::new(Vec::<(String, usize)>::new()));
    let sink = Arc::clone(&log);
    laravel::db::listen(move |query| {
        sink.lock()
            .unwrap()
            .push((query.sql.clone(), query.bindings.len()));
    });
    answer(&app, &[shop], Period::Month, now).await;
    let asked = std::mem::take(&mut *log.lock().unwrap());
    let host = laravel::resolve::<dyn orbit_extension::Host>()
        .await
        .unwrap();
    let mut fastest = Duration::MAX;
    for _ in 0..5 {
        let started = Instant::now();
        let data = read(&*host, true, &[shop], Period::Month, now)
            .await
            .unwrap();
        fastest = fastest.min(started.elapsed());
        let data = serde_json::to_value(data).unwrap();
        let opened = &series(&data, "pull_requests", "opened")["current"]["value"];
        assert!(opened.as_f64().unwrap() > 4900.0, "{opened}");
        assert!(data["task_medians"]["pr_queue_wait_ms"]["current"]["value"].is_number());
    }
    println!("a month with 5,000 pull requests took {fastest:?}");
    assert!(fastest < Duration::from_millis(200), "{fastest:?}");

    for part in ["pull_requests_opened", "tasks_group_merged"] {
        let (sql, bindings) = asked.iter().find(|(sql, _)| sql.contains(part)).unwrap();
        let explain = laravel::db::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}"));
        let connection = laravel::db::default_connection().unwrap();
        let mut query = connection.query(explain);
        for _ in 0..*bindings {
            query = query.bind("[]");
        }
        let steps = query.select().await.unwrap();
        let steps = steps.iter().map(|row| row.try_get::<String>(3).unwrap());
        let steps: Vec<_> = steps.collect();
        println!("{steps:#?}");
        let tables = ["q", "t", "p"];
        let of_rows = steps.iter().filter(|step| {
            let table = step.split(' ').nth(1);
            tables.contains(&table.unwrap_or_default())
        });
        let of_rows: Vec<_> = of_rows.collect();
        assert!(!of_rows.is_empty());
        for step in of_rows {
            assert!(step.starts_with("SEARCH"), "{step}");
        }
        if part == "pull_requests_opened" {
            for index in [
                "q USING COVERING INDEX pull_requests_opened (project_id=? AND created_at>?)",
                "q USING INDEX pull_requests_ended (project_id=? AND <expr>>?)",
                "q USING INDEX pull_requests_state_order (state=?)",
            ] {
                assert!(steps.iter().any(|step| step.ends_with(index)), "{index}");
            }
        } else {
            let range = "(merged_at>? AND merged_at<?)";
            assert!(steps.iter().any(|step| step.ends_with(range)), "{range}");
        }
    }
}

/// Adds a completed task that published a pull request, merged at `merged` after the given minutes.
async fn task(project: i64, number: i64, merged: DateTime<Utc>, [review, ready, queue]: [i64; 3]) {
    let before = |minutes| db::ts(merged - TimeDelta::minutes(minutes));
    let id: i64 = db::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, merged_at, ended_at, created_at, updated_at)
         VALUES (?1, ?2, 'synthetic-title', 't', 'completed', ?3, ?3, ?3, ?3) RETURNING id",
    )
    .unwrap()
    .bind(project)
    .bind(number)
    .bind(db::ts(merged))
    .scalar()
    .await
    .unwrap()
    .unwrap();
    db::sql(
        "INSERT INTO task_publications (task_id, pull_request, published_at, pr_ready_at, pr_enqueued_at)
         SELECT ?1, json_object('number', ?5, 'url', 'https://github.com/acme/' || slug || '/pull/' || ?5), ?2, ?3, ?4
         FROM projects WHERE id = ?6",
    )
    .unwrap()
    .bind(id)
    .bind(before(review + ready + queue))
    .bind(before(ready + queue))
    .bind(before(queue))
    .bind(number)
    .bind(project)
    .statement()
    .await
    .unwrap();
}

fn medians(data: &Value, window: &str) -> [Value; 3] {
    [
        "pr_review_wait_ms",
        "pr_ready_to_enqueue_ms",
        "pr_queue_wait_ms",
    ]
    .map(|field| data["task_medians"][field][window]["value"].clone())
}

#[laravel::test(app = crate::app::testing)]
async fn the_medians_are_those_of_the_tasks_merged_in_each_window(app: Application) {
    let shop = connected("shop", end()).await;
    let late = project("late", None).await;
    connect(late, end() - TimeDelta::hours(5), Some(end())).await;
    let ago = |hours| end() - TimeDelta::hours(hours);
    for (number, hours, times) in [
        (1, 1, [10, 1, 5]),
        (2, 2, [20, 2, 6]),
        (3, 3, [30, 3, 7]),
        (4, 4, [90, 9, 9]),
        (5, 30, [2, 2, 2]),
        (6, 60, [1, 1, 1]),
    ] {
        task(shop, number, ago(hours), times).await;
    }
    let off = answer(&app, &[shop], Period::Day, end()).await;
    assert_eq!(
        off["sources"]["tasks"],
        json!({"status": "unavailable", "reason": "disabled", "observed_at": null})
    );
    assert_eq!(medians(&off, "current"), [(); 3].map(|()| Value::Null));
    assert_eq!(
        off["task_medians"]["pr_queue_wait_ms"]["current"]["reasons"],
        json!(["unavailable"])
    );

    db::extensions::set("tasks", true).await.unwrap();
    let minutes = |all: [i64; 3]| all.map(|one| json!((one * 60_000) as f64));
    let data = answer(&app, &[shop], Period::Day, end()).await;
    assert_eq!(medians(&data, "current"), minutes([20, 2, 6]));
    assert_eq!(medians(&data, "previous"), minutes([2, 2, 2]));
    let review = &data["task_medians"]["pr_review_wait_ms"];
    assert_eq!(
        review["change"],
        json!({"difference": 1_080_000.0, "ratio": 9.0})
    );
    assert_eq!(data["sources"]["tasks"]["status"], "available");

    // What the tasks of a repository did before it was connected is in no number either.
    task(late, 1, ago(6), [500, 500, 500]).await;
    let only = answer(&app, &[late], Period::Day, end()).await;
    let wait = &only["task_medians"]["pr_queue_wait_ms"];
    assert_eq!(
        wait["current"]["reasons"],
        json!(["no_events", "not_connected"])
    );
    assert_eq!(wait["previous"]["reasons"], json!(["not_connected"]));
}

async fn node(name: &str, ip: Ipv4Addr) {
    db::insert_node(name, "10.1.2.3", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    db::access::set_address(name, Some(&ip.to_string()))
        .await
        .unwrap();
}

async fn seen(app: &Application, query: &str) -> Value {
    let response = app.get(format!("{PATH}?{query}")).with_ip(READER_IP).await;
    response.assert_ok();
    let data = response.json()["data"].clone();
    assert_fits("InsightsPullRequests", &data);
    data
}

/// A reader gets the numbers of the repositories that it reaches, and nothing says that there are others.
#[laravel::test(app = crate::app::testing)]
async fn a_reader_gets_only_the_repositories_that_it_reaches(app: Application) {
    state(&app).await;
    db::extensions::set("tasks", true).await.unwrap();
    let now = Utc::now();
    let ago = |minutes| now - TimeDelta::minutes(minutes);
    node(READER, READER_IP).await;
    for (host, name) in [(14, "app"), (15, "elsewhere"), (16, "empty")] {
        node(name, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    let own = project("own", Some("app")).await;
    let hidden = project("hidden", Some("elsewhere")).await;
    let nowhere = project("nowhere", None).await;
    for id in [own, hidden, nowhere] {
        connect(id, ago(100_000), Some(now)).await;
    }
    for (id, pulls, took) in [(own, 3, 10), (hidden, 40, 500), (nowhere, 50, 900)] {
        for number in 1..=pulls {
            pull(id, number, ago(took + 5), Now::Merged(ago(5))).await;
            task(id, number, ago(5), [took, took, took]).await;
        }
        pull(id, 100, ago(3), Now::Open).await;
    }
    // GitHub keeps something from the Hub of another repository only.
    db::pull_requests::mark_rate_limited(
        hidden,
        "github.com/acme/hidden",
        now + TimeDelta::hours(1),
        now,
    )
    .await
    .unwrap();

    let refused = app
        .get(format!("{PATH}?period=24h"))
        .with_ip(READER_IP)
        .await;
    refused.assert_status(403);
    assert!(!refused.text().contains("own"));

    // A grant to a node without any repository.
    let grant = async |node| {
        let granted = db::access::add_grant(READER, node, Utc::now()).await;
        assert!(granted.unwrap());
    };
    grant("empty").await;
    let nothing = seen(&app, "period=24h").await;
    assert_eq!(nothing["series"], json!([]));
    assert_eq!(nothing["projects"], json!({"found": [], "more": false}));
    assert_eq!(nothing["task_medians"], Value::Null);
    let quiet = json!({"status": "available", "reason": null, "observed_at": null});
    assert_eq!(nothing["sources"], json!({"github": quiet, "tasks": quiet}));

    grant("app").await;
    let some = seen(&app, "period=24h").await;
    assert_eq!(some["scope"], "granted");
    let found = some["projects"]["found"].as_array().unwrap();
    assert_eq!((found.len(), &found[0]["slug"]), (1, &json!("own")));
    assert_eq!(
        (&found[0]["path"], &some["projects"]["more"]),
        (&Value::Null, &json!(false))
    );
    for (metric, group, value) in [
        ("open_pull_requests", "open", 1.0),
        ("pull_requests", "opened", 4.0),
        ("pull_requests", "merged", 3.0),
        ("open_to_merge_seconds", "p50", 600.0),
        ("open_to_merge_seconds", "p95", 600.0),
    ] {
        let shown = &series(&some, metric, group)["current"];
        assert_eq!(shown["value"], value, "{metric} {group}");
    }
    assert_eq!(
        medians(&some, "current"),
        [(); 3].map(|()| json!(600_000.0))
    );
    assert_eq!(some["sources"]["github"]["status"], "available");
    for hidden in ["hidden", "nowhere", "elsewhere", "rate_limited"] {
        assert!(!some.to_string().contains(hidden), "{hidden}");
    }
    let mut only = seen(&app, "period=24h&project=own").await;
    assert_eq!(only["project"]["id"], own);
    only["project"] = Value::Null;
    assert_eq!(only["series"], some["series"]);

    // One out of reach answers as one that does not exist, by its name and by its ID.
    let mut refusals = BTreeSet::new();
    for name in [
        "hidden",
        "nowhere",
        "missing",
        &hidden.to_string(),
        "999999",
    ] {
        let response = app
            .get(format!("{PATH}?period=24h&project={name}"))
            .with_ip(READER_IP)
            .await;
        response.assert_status(404);
        let mut error = response.json()["error"].clone();
        error.as_object_mut().unwrap().remove("request_id");
        refusals.insert(error.to_string());
    }
    assert_eq!(refusals.len(), 1, "{refusals:?}");

    let all = app.get(format!("{PATH}?period=24h")).await.json()["data"].clone();
    assert_eq!(all["scope"], "fleet");
    assert_eq!(
        series(&all, "pull_requests", "merged")["current"]["value"],
        93.0
    );
    assert_eq!(medians(&all, "current")[0], 54_000_000.0);
}

/// The name of a Project that the reader does not reach takes no ID from one that it does, and says nothing of itself.
#[laravel::test(app = crate::app::testing)]
async fn a_hidden_slug_takes_no_id_from_a_visible_project(app: Application) {
    state(&app).await;
    let now = Utc::now();
    node(READER, READER_IP).await;
    for (host, name) in [(14, "app"), (15, "elsewhere")] {
        node(name, Ipv4Addr::new(10, 44, 0, host)).await;
    }
    db::access::add_grant(READER, "app", now).await.unwrap();
    let own = project("own", Some("app")).await;
    connect(own, now - TimeDelta::days(90), Some(now)).await;
    pull(own, 1, now - TimeDelta::minutes(9), Now::Open).await;
    let before = seen(&app, &format!("period=24h&project={own}")).await;
    assert_eq!(before["project"]["id"], own);

    // A slug can be a number, and this one is the ID of the visible Project.
    let hidden = project(&own.to_string(), Some("elsewhere")).await;
    connect(hidden, now - TimeDelta::days(90), Some(now)).await;
    let after = seen(&app, &format!("period=24h&project={own}")).await;
    for part in ["project", "series", "projects"] {
        assert_eq!(after[part], before[part], "{part}");
    }
    let mut refusals = BTreeSet::new();
    for name in [hidden.to_string(), "999999".into(), "missing".into()] {
        let response = app
            .get(format!("{PATH}?period=24h&project={name}"))
            .with_ip(READER_IP)
            .await;
        response.assert_status(404);
        refusals.insert(response.json()["error"]["message"].to_string());
    }
    assert_eq!(refusals.len(), 1, "{refusals:?}");
    // Who reaches both gets the one with that slug, as the list does.
    let all = app.get(format!("{PATH}?period=24h&project={own}")).await;
    assert_eq!(all.json()["data"]["project"]["id"], hidden);
}

/// What GitHub kept from the Hub is missing since the last complete read, which the answer names. What is stored stays, and the
/// number of open ones is that of the list.
#[laravel::test(app = crate::app::testing)]
async fn a_limit_or_refusal_of_github_is_told_with_the_last_good_read(app: Application) {
    let last = at("2026-12-30T08:15:00Z");
    let shop = project("shop", None).await;
    connect(shop, at("2026-06-01T00:00:00Z"), Some(last)).await;
    pull(
        shop,
        1,
        at("2026-12-30T07:10:00Z"),
        Now::Merged(at("2026-12-30T07:20:00Z")),
    )
    .await;
    pull(shop, 2, at("2026-12-30T08:10:00Z"), Now::Open).await;
    pull(shop, 3, at("2026-12-30T09:10:00Z"), Now::Open).await;
    let blog = connected("blog", end()).await;
    pull(
        blog,
        1,
        at("2026-12-30T09:30:00Z"),
        Now::Merged(at("2026-12-30T09:40:00Z")),
    )
    .await;

    let set = async |statement: &'static str| {
        let query = db::sql(statement).unwrap().bind(shop);
        query.statement().await.unwrap();
    };
    let clear =
        "UPDATE pr_sources SET state = 'current', merge_queue_error = NULL WHERE project_id = ?1";
    for (statement, reason) in [
        (
            "UPDATE pr_sources SET state = 'rate_limited' WHERE project_id = ?1",
            "rate_limited",
        ),
        (
            "UPDATE pr_sources SET merge_queue_error = 'synthetic-hunter2' WHERE project_id = ?1",
            "refused",
        ),
        // Without a word, for two hours.
        (clear, "unavailable"),
    ] {
        set(statement).await;
        let data = answer(&app, &[shop, blog], Period::Day, end()).await;
        let told =
            json!({"status": "partial", "reason": reason, "observed_at": "2026-12-30T08:15:00Z"});
        assert_eq!(data["sources"]["github"], told);
        let found = data["projects"]["found"].as_array().unwrap();
        let of = |slug: &str| found.iter().find(|one| one["slug"] == slug).unwrap();
        assert_eq!(of("shop")["github"], told);
        assert_eq!(of("blog")["github"]["status"], "available");
        assert_eq!(of("shop")["open"]["current"]["value"], 2.0);

        let own = answer(&app, &[shop], Period::Day, end()).await;
        // Hour 21 is the one of the last read. One pull request was still heard of in the next.
        let opened = &series(&own, "pull_requests", "opened")["current"];
        assert_eq!(
            numbers(opened)[20..],
            [Some(1.0), Some(1.0), Some(1.0), None]
        );
        let late = |first: usize, last: usize, coverage: &str| json!({"first": first, "last": last, "coverage": coverage, "reasons": [reason]});
        assert_eq!(
            opened["incomplete"],
            json!([late(21, 22, "incomplete"), late(23, 23, "gap")])
        );
        let open = &series(&own, "open_pull_requests", "open")["current"];
        assert_eq!(numbers(open)[20..], [0.0, 1.0, 2.0, 2.0].map(Some));
        assert_eq!(
            (&open["value"], &open["coverage"]),
            (&json!(2.0), &json!("incomplete"))
        );
        assert!(!data.to_string().contains("hunter2"));
        set(clear).await;
    }

    // GitHub ended the access: nothing of the repository is stored any more. That and the last read are still told.
    db::pull_requests::purge_project(shop).await.unwrap();
    db::pull_requests::purge_project(shop).await.unwrap();
    let gone = json!({"status": "unavailable", "reason": "refused", "observed_at": "2026-12-30T08:15:00Z"});
    let own = answer(&app, &[shop], Period::Day, end()).await;
    assert_eq!(own["sources"]["github"], gone);
    let found = &own["projects"]["found"][0];
    assert_eq!(
        (&found["github"], &found["repository"]),
        (&gone, &json!("acme/shop"))
    );
    for field in ["merged", "opened", "open"] {
        let none = json!({"value": null, "coverage": "gap", "reasons": ["refused"]});
        assert_eq!(found[field]["current"], none, "{field}");
    }
    let both = answer(&app, &[shop, blog], Period::Day, end()).await;
    assert_eq!(both["sources"]["github"]["status"], "partial");
    let merged = &series(&both, "pull_requests", "merged")["current"];
    assert_eq!(
        (&merged["value"], &merged["reasons"]),
        (&json!(1.0), &json!(["refused"]))
    );

    // The next answer of GitHub connects it anew. A Project that was never read says so.
    let source = db::pull_requests::PrSource {
        project_id: shop,
        installation_id: 1,
        repository_id: 7,
        repository: "acme/shop".into(),
        state: db::pull_requests::SourceState::Current,
        retry_after: None,
        last_reconciled_at: Some(end()),
        degraded_reason: None,
        updated_at: at("2026-12-30T10:00:00Z"),
    };
    db::pull_requests::upsert_source(&source, "github.com/acme/shop")
        .await
        .unwrap();
    let later = db::pull_requests::PrSource {
        updated_at: end(),
        ..source
    };
    db::pull_requests::upsert_source(&later, "github.com/acme/shop")
        .await
        .unwrap();
    let back = answer(&app, &[shop], Period::Day, end()).await;
    assert_eq!(back["sources"]["github"]["status"], "available");
    let merged = &series(&back, "pull_requests", "merged")["current"];
    assert_eq!(numbers(merged)[22..], [None, Some(0.0)]);
    assert_eq!(merged["reasons"], json!(["not_connected"]));
    let never = project("never", None).await;
    let never = answer(&app, &[never], Period::Day, end()).await;
    let unread = json!({"status": "unavailable", "reason": "unavailable", "observed_at": null});
    assert_eq!(never["sources"]["github"], unread);
    assert_eq!(
        series(&never, "open_pull_requests", "open")["current"]["value"],
        Value::Null
    );
}

/// The sample is the answer to what the page tells: `blog` was connected in the morning.
#[laravel::test(app = crate::app::testing)]
async fn the_wire_sample_is_what_the_hub_answers_and_the_one_in_the_docs(app: Application) {
    let sample = include_str!("../../../../../contracts/insights-pull-requests.json");
    let page = include_str!("../../../../../docs/api/insights/pull-requests.mdx");
    let day = |text: &str| at(&format!("2026-12-{text}Z"));
    let last = Some(day("30T10:38:20"));
    let shop = project("shop", None).await;
    connect(shop, day("01T00:00:00"), last).await;
    let blog = project("blog", None).await;
    connect(blog, day("30T08:30:00"), last).await;
    db::extensions::set("tasks", true).await.unwrap();
    for (number, opened, now) in [
        (1, "28T12:05:00", Now::Merged(day("28T13:05:00"))),
        (2, "28T14:00:00", Now::Merged(day("29T09:00:00"))),
        (3, "29T08:00:00", Now::Merged(day("29T14:30:00"))),
        (4, "29T11:20:00", Now::Merged(day("29T12:00:00"))),
        (5, "29T15:10:00", Now::Merged(day("30T07:10:00"))),
        (6, "29T16:00:00", Now::Closed(day("29T18:00:00"))),
        (7, "30T07:45:00", Now::Open),
        (8, "30T10:15:00", Now::Open),
    ] {
        pull(shop, number, day(opened), now).await;
    }
    pull(blog, 1, day("21T09:00:00"), Now::Open).await;
    pull(blog, 2, day("30T09:00:00"), Now::Merged(day("30T09:50:00"))).await;
    task(shop, 1, day("28T13:05:00"), [40, 2, 18]).await;
    task(shop, 2, day("29T14:30:00"), [350, 5, 35]).await;
    task(shop, 3, day("29T12:00:00"), [25, 1, 14]).await;
    task(shop, 4, day("30T07:10:00"), [900, 10, 50]).await;

    let data = answer(&app, &[shop, blog], Period::Day, end()).await;
    let sample_data: Value = serde_json::from_str(sample).unwrap_or_default();
    assert_eq!(sample_data["data"], data, "{}", json!({"data": data}));
    assert!(page.contains(&format!("```json\n{sample}```")));
}
