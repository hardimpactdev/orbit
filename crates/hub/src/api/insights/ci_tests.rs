//! `insights:ci` on seeded records, at a fixed time.

use std::net::IpAddr;

use axum::http::{Method, StatusCode};
use laravel::Application;
use serde_json::{Value, json};

use super::*;
use crate::{
    access,
    api::{
        insights::tests::assert_fits,
        tests::{HubRequests, SERVING_IP, state},
    },
    db,
};

const ORBIT: i64 = 1_486_801_149;
const READER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 44, 0, 60));

fn end() -> DateTime<Utc> {
    "2027-01-01T10:42:05Z".parse().unwrap()
}

/// So many seconds before the end.
fn ago(seconds: i64) -> DateTime<Utc> {
    end() - TimeDelta::seconds(seconds)
}

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// A job created so many seconds before the end that no runner has taken yet.
fn queued(id: i64, name: &str, label: &str, created: i64) -> adb::Job {
    adb::Job {
        job_id: id,
        name: Some(name.into()),
        labels: vec![label.into()],
        status: Status::Queued,
        created_at: ago(created),
        started_at: None,
        completed_at: None,
        runner_id: None,
        runner_name: None,
        conclusion: None,
        read_at: end(),
    }
}

/// `job` after it waited and ran so many seconds on a runner.
fn ran(job: adb::Job, wait: i64, took: i64, runner: (i64, &str), conclusion: &str) -> adb::Job {
    let started = job.created_at + TimeDelta::seconds(wait);
    adb::Job {
        status: Status::Completed,
        started_at: Some(started),
        completed_at: Some(started + TimeDelta::seconds(took)),
        runner_id: Some(runner.0),
        runner_name: Some(runner.1.into()),
        conclusion: Some(conclusion.into()),
        ..job
    }
}

const BEAST: (i64, &str) = (31, "orbit-linux-beast-1");
const HOSTED: (i64, &str) = (1204, "GitHub Actions 1204");

async fn store(run: (i64, i64), workflow: &str, active: bool, jobs: Vec<adb::Job>) {
    let attempt = adb::Attempt {
        repository_id: ORBIT,
        run_id: run.0,
        run_attempt: run.1,
        workflow: workflow.into(),
        head_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        event: "push".into(),
        pull_request: None,
        status: if active {
            Status::InProgress
        } else {
            Status::Completed
        },
        completed_at: (!active).then(end),
        read_at: end(),
    };
    let observed = [adb::Observed { attempt, jobs }];
    adb::record(ORBIT, &observed, &adb::Progress::default(), end())
        .await
        .unwrap();
}

/// A reconciliation that ended so many seconds before the end, with a discovery that began at `from`.
async fn reconciled(from: i64, at: i64) {
    let progress = adb::Progress {
        reconciled_at: Some(ago(at)),
        discovered_from: Some(ago(from)),
        discovery: adb::Discovery::Done,
    };
    adb::record(ORBIT, &[], &progress, ago(at)).await.unwrap();
}

async fn observed(app: &Application) -> crate::api::tests::TestState {
    let s = state(app).await;
    adb::add_source(ORBIT, 20, end()).await.unwrap();
    s
}

async fn seen_by(app: &Application, peer: IpAddr, period: Period) -> Value {
    let s = state(app).await;
    let caller = access::caller(peer).await.unwrap().unwrap();
    let read = read(&s, &caller, period, end()).await.unwrap();
    let shown = serde_json::to_value(read).unwrap();
    assert_fits("InsightsCi", &shown);
    shown
}

async fn shown(app: &Application, period: Period) -> Value {
    seen_by(app, SERVING_IP.into(), period).await
}

fn named<'a>(list: &'a Value, name: &str) -> &'a Value {
    let mut all = list["found"].as_array().unwrap().iter();
    all.find(|one| one["name"] == name)
        .unwrap_or_else(|| panic!("no {name} in {list:#}"))
}

fn series<'a>(shown: &'a Value, group: &str) -> &'a Value {
    let mut all = shown["series"].as_array().unwrap().iter();
    all.find(|one| one["group"] == group).unwrap()
}

async fn runners(ids: &[i64]) {
    let seen: Vec<ci_runners::Seen> = ids
        .iter()
        .map(|id| ci_runners::Seen {
            id: *id,
            name: format!("orbit-linux-beast-{}", id - 30),
            labels: vec!["self-hosted".into(), "orbit-linux".into()],
            status: "online".into(),
        })
        .collect();
    ci_runners::record(Listed::Repository(ORBIT), &seen, true, end())
        .await
        .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn jobs_waits_and_durations_are_told_by_workflow_and_kind_of_runner(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    runners(&[31, 32]).await;
    let skipped = adb::Job {
        labels: vec![],
        ..ran(
            queued(4, "deploy", "x", 10 * HOUR),
            0,
            0,
            (0, ""),
            "skipped",
        )
    };
    let never_taken = adb::Job {
        runner_id: None,
        runner_name: None,
        ..ran(
            queued(5, "nats", "orbit-linux", 10 * HOUR),
            7000,
            0,
            (0, ""),
            "cancelled",
        )
    };
    store(
        (1, 1),
        "CI",
        false,
        vec![
            ran(
                queued(1, "rust", "orbit-linux", 10 * HOUR),
                1200,
                600,
                BEAST,
                "success",
            ),
            ran(
                queued(2, "docs", "ubuntu-24.04", 10 * HOUR),
                30,
                120,
                HOSTED,
                "failure",
            ),
            // GitHub hosts this one too, and only its runner says so.
            ran(
                queued(3, "mac", "xcode-27", 10 * HOUR),
                10,
                100,
                HOSTED,
                "success",
            ),
            skipped,
            never_taken,
        ],
    )
    .await;
    // It waits now, longer than any other did.
    store(
        (2, 1),
        "CI",
        true,
        vec![queued(6, "rust", "orbit-linux", 1800)],
    )
    .await;
    store(
        (3, 1),
        "Release",
        false,
        vec![ran(
            queued(7, "build", "custom", 5 * HOUR),
            5,
            50,
            (99, "box"),
            "timed_out",
        )],
    )
    .await;
    store(
        (4, 1),
        "CI",
        false,
        vec![ran(
            queued(8, "rust", "orbit-linux", DAY + 10 * HOUR),
            60,
            400,
            BEAST,
            "success",
        )],
    )
    .await;

    let all = shown(&app, Period::Day).await;
    assert_eq!(all["scope"], "fleet");
    for (group, current, previous) in [
        ("total", 7.0, 1.0),
        ("failed", 2.0, 0.0),
        ("cancelled", 1.0, 0.0),
        ("skipped", 1.0, 0.0),
        ("longest", 1800.0, 60.0),
    ] {
        let one = series(&all, group);
        assert_eq!(one["estimated"], false);
        for (window, value) in [("current", current), ("previous", previous)] {
            assert_eq!(one[window]["value"], value, "{group} {window}");
            assert_eq!(one[window]["coverage"], "complete");
        }
        assert_eq!(one["change"]["difference"], current - previous, "{group}");
    }
    let total = series(&all, "total")["current"]["values"]
        .as_array()
        .unwrap();
    assert_eq!(total.len(), 24);
    // Created at 00:42, in the hour from midnight; the one that waits at 10:12.
    assert_eq!(
        (&total[13], &total[23], &total[0]),
        (&json!(5.0), &json!(1.0), &json!(0.0))
    );

    let ci = named(&all["workflows"], "CI");
    assert_eq!(ci["repository"], "hardimpactdev/orbit");
    assert_eq!(ci["jobs"]["current"]["value"], 6.0);
    assert_eq!(ci["failed"]["current"]["value"], 1.0);
    // The median of the two that succeeded. The failed, cancelled and skipped ones say nothing of it.
    assert_eq!(ci["usual_duration"]["current"]["value"], 350.0);
    assert_eq!(ci["usual_duration"]["previous"]["value"], 400.0);
    assert_eq!(
        ci["usual_duration"]["change"],
        json!({"difference": -50.0, "ratio": -0.125})
    );
    let release = named(&all["workflows"], "Release");
    assert_eq!(release["usual_duration"]["current"]["value"], Value::Null);
    assert_eq!(
        release["usual_duration"]["current"]["reasons"],
        json!(["no_events"])
    );
    assert_eq!(release["jobs"]["previous"]["value"], 0.0);

    let kinds = &all["runner_kinds"];
    assert_eq!(
        kinds["found"].as_array().unwrap().len(),
        4,
        "none without labels"
    );
    for (name, hosted, jobs, wait) in [
        ("orbit-linux", json!(false), 3.0, 1800.0),
        ("ubuntu-24.04", json!(true), 1.0, 30.0),
        ("xcode-27", json!(true), 1.0, 10.0),
        ("custom", Value::Null, 1.0, 5.0),
    ] {
        let kind = named(kinds, name);
        assert_eq!(kind["hosted"], hosted, "{name}");
        assert_eq!(kind["jobs"]["current"]["value"], jobs, "{name}");
        // The one that was cancelled before a runner took it is no wait of 7000 seconds.
        assert_eq!(kind["longest_wait"]["current"]["value"], wait, "{name}");
    }

    let github = &all["sources"]["github"];
    assert_eq!(
        (&github["status"], &github["reason"]),
        (&json!("available"), &Value::Null)
    );
    assert_eq!(github["observed_at"], json!(ago(60)));
}

#[laravel::test(app = crate::app::testing)]
async fn the_share_that_a_runner_worked_has_every_attempt_and_the_one_that_did_nothing(
    app: Application,
) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    runners(&[31, 32]).await;
    let job = |id, created| queued(id, "rust", "orbit-linux", created);
    store(
        (1, 1),
        "CI",
        false,
        vec![ran(job(1, 10 * HOUR), 0, 3600, BEAST, "failure")],
    )
    .await;
    store(
        (1, 2),
        "CI",
        false,
        vec![ran(job(2, 8 * HOUR), 0, 1800, BEAST, "success")],
    )
    .await;
    // It began before the window and reached an hour into it.
    let start = 23 * HOUR + 42 * 60 + 5;
    store(
        (2, 1),
        "CI",
        false,
        vec![ran(job(3, start + HOUR), 0, 2 * HOUR, BEAST, "success")],
    )
    .await;
    // GitHub listed this one before it was removed.
    runners(&[31, 32, 33]).await;
    ci_runners::record(
        Listed::Repository(ORBIT),
        &[],
        false,
        end() + TimeDelta::seconds(1),
    )
    .await
    .unwrap();

    let all = shown(&app, Period::Day).await;
    assert_eq!(
        series(&all, "total")["current"]["value"],
        1.0,
        "run again is one job"
    );
    assert_eq!(series(&all, "failed")["current"]["value"], 0.0);
    let found = all["runners"]["found"].as_array().unwrap();
    let names: Vec<_> = found
        .iter()
        .map(|one| one["runner_id"].as_i64().unwrap())
        .collect();
    assert_eq!(names, [31, 32], "the busiest first");
    let share = (3600.0 + 1800.0 + 3600.0) / f64::from(i32::try_from(start).unwrap());
    assert_eq!(found[0]["work"]["current"]["value"], rounded(share));
    assert_eq!(found[0]["work"]["current"]["coverage"], "complete");
    assert_eq!(
        found[0]["jobs"]["current"]["value"], 2.0,
        "each attempt was work"
    );
    assert_eq!(found[1]["work"]["current"]["value"], 0.0);
    assert_eq!(found[1]["registered"], true);
}

#[laravel::test(app = crate::app::testing)]
async fn what_github_refused_is_a_gap_and_never_zero(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 2 * HOUR).await;
    runners(&[31]).await;
    let at_refusal = |job: adb::Job| adb::Job {
        read_at: ago(2 * HOUR),
        ..job
    };
    store(
        (1, 1),
        "CI",
        true,
        vec![
            at_refusal(queued(1, "rust", "orbit-linux", 2 * HOUR + 300)),
            ran(
                queued(2, "docs", "ubuntu-24.04", 10 * HOUR),
                30,
                120,
                HOSTED,
                "success",
            ),
        ],
    )
    .await;
    adb::mark_rate_limited(ORBIT, end(), "github.rate_limited", ago(HOUR))
        .await
        .unwrap();

    let all = shown(&app, Period::Day).await;
    let total = &series(&all, "total")["current"];
    let values = total["values"].as_array().unwrap();
    // Refused from 08:42: that hour is partly known, and the two after it are not.
    assert_eq!(values[20], 0.0);
    assert_eq!(values[21..], [json!(1.0), Value::Null, Value::Null]);
    assert_eq!(
        total["incomplete"],
        json!([
            {"first": 21, "last": 21, "coverage": "incomplete", "reasons": ["refused"]},
            {"first": 22, "last": 23, "coverage": "gap", "reasons": ["refused"]},
        ])
    );
    assert_eq!(
        (&total["value"], &total["coverage"]),
        (&json!(2.0), &json!("incomplete"))
    );
    let failed = &series(&all, "failed")["current"]["values"];
    assert_eq!(
        failed[21],
        Value::Null,
        "no failure is known, which is no zero"
    );
    assert_eq!(
        series(&all, "total")["change"],
        Value::Null,
        "too much is missing"
    );
    // It waited when the Hub last saw it. What it did since is not known.
    assert_eq!(series(&all, "longest")["current"]["value"], 300.0);

    let github = &all["sources"]["github"];
    assert_eq!(
        (&github["status"], &github["observed_at"]),
        (&json!("partial"), &json!(ago(2 * HOUR)))
    );
    assert_eq!(
        all["repositories"][0]["refusal_code"],
        "github.rate_limited"
    );
    // The idle runner did nothing in the time that was observed.
    let work = &all["runners"]["found"][0]["work"]["current"];
    assert_eq!(
        (&work["value"], &work["reasons"]),
        (&json!(0.0), &json!(["refused"]))
    );

    // GitHub answers again two days later for the last day only: what lies before stays a gap.
    let later = end() + TimeDelta::days(2);
    let progress = adb::Progress {
        reconciled_at: Some(later),
        discovered_from: Some(later - TimeDelta::days(1)),
        discovery: adb::Discovery::Done,
    };
    adb::record(ORBIT, &[], &progress, later).await.unwrap();
    let s = state(&app).await;
    let caller = access::caller(SERVING_IP.into()).await.unwrap().unwrap();
    let week = read(&s, &caller, Period::Week, later).await.unwrap();
    let week = serde_json::to_value(week).unwrap();
    assert_fits("InsightsCi", &week);
    let total = &series(&week, "total")["current"];
    let values = total["values"].as_array().unwrap();
    assert_eq!(values.last().unwrap(), &json!(0.0), "observed again");
    let gap = &total["incomplete"][1];
    assert_eq!(
        (&gap["coverage"], &gap["reasons"]),
        (&json!("gap"), &json!(["refused"]))
    );
}

#[laravel::test(app = crate::app::testing)]
async fn time_that_the_hub_did_not_read_or_keep_is_unread(app: Application) {
    observed(&app).await;
    let all = shown(&app, Period::Day).await;
    assert_eq!(
        all["sources"]["github"]["status"], "unavailable",
        "never read"
    );
    assert_eq!(all["sources"]["github"]["observed_at"], Value::Null);
    assert_eq!(series(&all, "total")["current"]["value"], Value::Null);
    assert_eq!(
        series(&all, "total")["current"]["reasons"],
        json!(["unread"])
    );

    // Refused since the first read.
    adb::mark_unknown(ORBIT, "github.not_installed", ago(60))
        .await
        .unwrap();
    let all = shown(&app, Period::Day).await;
    assert_eq!(series(&all, "total")["current"]["value"], Value::Null);
    assert_eq!(
        series(&all, "total")["current"]["reasons"],
        json!(["refused", "unread"])
    );
    db::sql("UPDATE ci_actions_sources SET last_refused_at = NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();

    // The Hub was away for the last three hours, and nobody refused it.
    reconciled(50 * DAY, 3 * HOUR).await;
    let all = shown(&app, Period::Day).await;
    assert_eq!(
        series(&all, "total")["current"]["reasons"],
        json!(["unread"])
    );
    reconciled(3 * HOUR + 900, 60).await;
    let month = shown(&app, Period::Month).await;
    let total = series(&month, "total");
    assert_eq!(total["current"]["coverage"], "complete");
    assert_eq!(total["previous"]["value"], Value::Null, "no longer kept");
    assert_eq!(total["previous"]["reasons"], json!(["unread"]));
    assert_eq!(total["change"], Value::Null);
}

#[laravel::test(app = crate::app::testing)]
async fn more_jobs_than_one_read_takes_leave_a_gap_before_them(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    store((1, 1), "CI", false, vec![]).await;
    // One more than is read, one each six seconds.
    db::sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
         INSERT INTO ci_actions_jobs (repository_id, run_id, run_attempt, job_id, labels, status, created_at, read_at, name)
         SELECT ?2, 1, 1, i, '[]', 'completed',
            strftime('%Y-%m-%d %H:%M:%S+00:00', '2027-01-01 10:42:00', (-6 * i) || ' seconds'),
            '2027-01-01 10:42:00+00:00', i FROM n",
    )
    .unwrap()
    .bind(i64::try_from(adb::OVER_TIME_LIMIT).unwrap() + 1)
    .bind(ORBIT)
    .statement()
    .await
    .unwrap();
    let week = shown(&app, Period::Week).await;
    let total = &series(&week, "total")["current"];
    let limit = adb::OVER_TIME_LIMIT;
    assert_eq!(total["value"], f64::from(u32::try_from(limit).unwrap()));
    assert_eq!(total["reasons"], json!(["too_large"]));
    assert_eq!(total["incomplete"].as_array().unwrap().len(), 1);
}

#[laravel::test(app = crate::app::testing)]
async fn a_limited_reader_gets_sums_of_its_own_repositories_only(app: Application) {
    let s = observed(&app).await;
    reconciled(50 * DAY, 60).await;
    runners(&[31]).await;
    store(
        (1, 1),
        "CI",
        false,
        vec![ran(
            queued(1, "rust", "orbit-linux", HOUR),
            5,
            50,
            BEAST,
            "failure",
        )],
    )
    .await;
    let now = Utc::now();
    for (name, ip) in [("mini", "10.44.0.60"), ("shark", "10.44.0.61")] {
        db::access::insert_operator_node(name, ip, "linux", now)
            .await
            .unwrap();
    }
    let uri = "/api/v1/insights/ci?period=24h";
    let from = async |uri: &str| {
        let res = s.app.request(Method::GET, uri).with_ip(READER).await;
        let body: Value = serde_json::from_str(&res.text()).unwrap();
        (res.status(), body)
    };
    for uri in [uri, "/api/v1/ci/jobs"] {
        let (status, body) = from(uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "node_access.required");
    }

    db::access::add_grant("mini", "shark", now).await.unwrap();
    let none = seen_by(&app, READER, Period::Day).await;
    assert_eq!(none["scope"], "granted");
    for empty in ["repositories", "series"] {
        assert_eq!(none[empty], json!([]));
    }
    for list in ["workflows", "runner_kinds", "runners"] {
        assert_eq!(
            none[list],
            json!({"found": [], "more": false, "reasons": []}),
            "{list}"
        );
    }
    assert!(!none.to_string().contains("beast"));

    let project = orbit_hub_test_support::github::project(
        "orbit",
        "ORB",
        "hardimpactdev/orbit",
        "github_app",
    );
    let project = project.await.id;
    db::sql("UPDATE projects SET node = (SELECT id FROM nodes WHERE name = 'shark') WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
    let own = seen_by(&app, READER, Period::Day).await;
    assert_eq!(series(&own, "failed")["current"]["value"], 1.0);
    assert_eq!(own["runners"]["found"][0]["name"], "orbit-linux-beast-1");

    let (status, body) = from(uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_fits("InsightsCi", &body["data"]);
    assert_eq!(
        body["data"]["repositories"][0]["repository"],
        "hardimpactdev/orbit"
    );
    for query in ["", "?period=1h", "?period=24h&by=runner"] {
        let (status, body) = from(&format!("/api/v1/insights/ci{query}")).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(body["error"]["code"], "validation.failed");
    }
}

/// `job` as it was stored before names were kept.
fn unnamed(job: adb::Job) -> adb::Job {
    adb::Job { name: None, ..job }
}

#[laravel::test(app = crate::app::testing)]
async fn a_retry_of_one_job_keeps_the_others_in_the_sums(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    let job = |id, hours| queued(id, "rust", "orbit-linux", hours * HOUR);
    // One run from before names were kept, and one with two jobs of the same name.
    for (run_id, legacy) in [(1, true), (2, false)] {
        let ids = run_id * 10;
        let stored = |job| if legacy { unnamed(job) } else { job };
        let first = vec![
            stored(ran(job(ids + 1, 9), 0, 60, BEAST, "success")),
            stored(ran(job(ids + 2, 8), 0, 60, BEAST, "failure")),
        ];
        store((run_id, 1), "CI", false, first).await;
        let retried = vec![ran(job(ids + 3, 7), 0, 60, BEAST, "success")];
        store((run_id, 2), "CI", false, retried).await;
    }
    runners(&[31]).await;
    let all = shown(&app, Period::Day).await;
    // Which of the two was run again is not known, so neither goes: the passed one can be retried too.
    assert_eq!(series(&all, "total")["current"]["value"], 6.0);
    assert_eq!(series(&all, "failed")["current"]["value"], 2.0);
    let ci = named(&all["workflows"], "CI");
    assert_eq!(ci["jobs"]["current"]["value"], 6.0);
    let kind = named(&all["runner_kinds"], "orbit-linux");
    assert_eq!(kind["jobs"]["current"]["value"], 6.0);
    let beast = named(&all["runners"], BEAST.1);
    assert_eq!(
        beast["jobs"]["current"]["value"], 6.0,
        "it ran each of them"
    );
}

/// The build was retried and its package followed, both on Linux. The test on the Mac failed by itself.
#[laravel::test(app = crate::app::testing)]
async fn a_retry_with_a_dependent_leaves_the_other_failure_in_the_sums(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    for (run_id, workflow, total, failed) in [(1, "Before", 5.0, 2.0), (2, "Since", 3.0, 1.0)] {
        // The first run is from before names were kept.
        let stored = |job| if run_id == 1 { unnamed(job) } else { job };
        let job =
            |place: i64, name, label, ago| queued(run_id * 10 + place, name, label, ago - run_id);
        let skipped = adb::Job {
            runner_id: None,
            runner_name: None,
            ..ran(
                job(3, "package", "orbit-linux", 9 * HOUR),
                0,
                0,
                (0, ""),
                "skipped",
            )
        };
        let first = vec![
            stored(ran(
                job(1, "build", "orbit-linux", 9 * HOUR),
                0,
                60,
                BEAST,
                "failure",
            )),
            stored(ran(
                job(2, "test", "orbit-mac", 9 * HOUR),
                0,
                60,
                (41, "mac"),
                "failure",
            )),
            stored(skipped),
        ];
        store((run_id, 1), workflow, false, first).await;
        let retried = vec![
            ran(
                job(4, "build", "orbit-linux", 8 * HOUR),
                0,
                60,
                BEAST,
                "success",
            ),
            ran(
                job(5, "package", "orbit-linux", 7 * HOUR),
                0,
                60,
                BEAST,
                "success",
            ),
        ];
        store((run_id, 2), workflow, false, retried).await;
        let all = shown(&app, Period::Day).await;
        let told = named(&all["workflows"], workflow);
        assert_eq!(told["jobs"]["current"]["value"], total, "{workflow}");
        assert_eq!(told["failed"]["current"]["value"], failed, "{workflow}");
    }
    runners(&[31]).await;
    let all = shown(&app, Period::Day).await;
    let mac = named(&all["runner_kinds"], "orbit-mac");
    assert_eq!(mac["failed"]["current"]["value"], 2.0, "one of each run");
    let beast = named(&all["runners"], BEAST.1);
    assert_eq!(
        beast["jobs"]["current"]["value"], 6.0,
        "it ran each of them"
    );
}

/// GitHub can list a job that was not run again with the new attempt. The runner did that work once.
#[laravel::test(app = crate::app::testing)]
async fn a_job_that_an_attempt_carries_over_is_work_done_once(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    runners(&[31]).await;
    let job = |id, name, hours| {
        ran(
            queued(id, name, "orbit-linux", hours * HOUR),
            0,
            60,
            BEAST,
            "success",
        )
    };
    store((1, 1), "CI", false, vec![job(1, "a", 9), job(2, "b", 8)]).await;
    store((1, 2), "CI", false, vec![job(11, "a", 9), job(12, "b", 7)]).await;
    let all = shown(&app, Period::Day).await;
    assert_eq!(series(&all, "total")["current"]["value"], 2.0);
    let beast = named(&all["runners"], BEAST.1);
    assert_eq!(beast["jobs"]["current"]["value"], 3.0);
}

/// Lets READER reach the observed repository through a Project.
async fn limited() {
    let now = Utc::now();
    for (name, ip) in [("mini", "10.44.0.60"), ("shark", "10.44.0.61")] {
        db::access::insert_operator_node(name, ip, "linux", now)
            .await
            .unwrap();
    }
    db::access::add_grant("mini", "shark", now).await.unwrap();
    let project = orbit_hub_test_support::github::project(
        "orbit",
        "ORB",
        "hardimpactdev/orbit",
        "github_app",
    );
    let project = project.await.id;
    db::sql("UPDATE projects SET node = (SELECT id FROM nodes WHERE name = 'shark') WHERE id = ?1")
        .unwrap()
        .bind(project)
        .statement()
        .await
        .unwrap();
}

/// GitHub answers a listing with the runners of `ids`, all with one label.
async fn listing(listed: Listed, ids: &[i64], label: &str, minute: i64) {
    let seen: Vec<ci_runners::Seen> = ids
        .iter()
        .map(|id| ci_runners::Seen {
            id: *id,
            name: format!("box-{id}"),
            labels: vec![label.into()],
            status: "online".into(),
        })
        .collect();
    ci_runners::record(listed, &seen, true, end() + TimeDelta::minutes(minute))
        .await
        .unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn a_listing_of_another_repository_or_organization_says_nothing_of_a_job(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    limited().await;
    let job = ran(
        queued(1, "build", "custom", HOUR),
        5,
        50,
        (99, "box-99"),
        "success",
    );
    store((1, 1), "CI", false, vec![job]).await;

    let unrelated = [Listed::Repository(9001), Listed::Organization(77)];
    let (alone, all) = (
        seen_by(&app, READER, Period::Day).await,
        shown(&app, Period::Day).await,
    );
    assert_eq!(
        named(&alone["runner_kinds"], "custom")["hosted"],
        Value::Null
    );
    assert_eq!(alone["runners"]["found"], json!([]));
    // The same label, and even the same runner ID, elsewhere. Then they are gone again.
    for (minute, ids) in [(1, &[99, 500][..]), (2, &[])] {
        for listed in unrelated {
            listing(listed, ids, "custom", minute).await;
        }
        assert_eq!(seen_by(&app, READER, Period::Day).await, alone, "{ids:?}");
        let fleet = shown(&app, Period::Day).await;
        let kind = |shown: &Value| named(&shown["runner_kinds"], "custom").clone();
        assert_eq!(kind(&fleet), kind(&all), "{ids:?}");
    }

    // The organization's own listing takes Hub access, as the inventory does. The source's installation is 20.
    listing(Listed::Organization(20), &[99, 7], "custom", 3).await;
    assert_eq!(seen_by(&app, READER, Period::Day).await, alone);
    let fleet = shown(&app, Period::Day).await;
    assert_eq!(named(&fleet["runner_kinds"], "custom")["hosted"], false);
    assert_eq!(named(&fleet["runners"], "box-99")["registered"], true);

    // That of the repository speaks of its jobs to whoever reaches it.
    listing(Listed::Repository(ORBIT), &[99, 8], "custom", 4).await;
    let own = seen_by(&app, READER, Period::Day).await;
    assert_eq!(named(&own["runner_kinds"], "custom")["hosted"], false);
    let found = own["runners"]["found"].as_array().unwrap();
    let ids: Vec<_> = found.iter().map(|one| &one["runner_id"]).collect();
    assert_eq!(ids, [99, 8]);
}

#[laravel::test(app = crate::app::testing)]
async fn whether_a_runner_is_registered_is_null_until_a_listing_tells(app: Application) {
    observed(&app).await;
    reconciled(50 * DAY, 60).await;
    let job = ran(
        queued(1, "build", "self-hosted", HOUR),
        0,
        1800,
        (99, "box-99"),
        "success",
    );
    store((1, 1), "CI", false, vec![job]).await;
    let registered = async || {
        let all = shown(&app, Period::Day).await;
        let one = named(&all["runners"], "box-99");
        assert!(one["work"]["current"]["value"].as_f64().unwrap() > 0.0);
        assert_eq!(one["jobs"]["current"]["value"], 1.0);
        one["registered"].clone()
    };
    assert_eq!(
        registered().await,
        Value::Null,
        "the inventory was never read"
    );
    // Another listing of the same installation that lacks it does not tell of this one.
    listing(Listed::Organization(20), &[7], "self-hosted", 1).await;
    assert_eq!(registered().await, Value::Null);
    listing(Listed::Repository(ORBIT), &[99], "self-hosted", 2).await;
    assert_eq!(registered().await, true);
    // A listing that GitHub refuses records nothing, so what was known last stays.
    adb::mark_rate_limited(ORBIT, end(), "github.rate_limited", ago(30))
        .await
        .unwrap();
    assert_eq!(registered().await, true);
    listing(Listed::Repository(ORBIT), &[], "self-hosted", 3).await;
    assert_eq!(registered().await, false, "GitHub removed it");
}

#[laravel::test(app = crate::app::testing)]
async fn a_read_of_one_head_after_a_refusal_closes_no_gap(app: Application) {
    observed(&app).await;
    // The last full read was ten minutes ago, the refusal five, and a webhook's read of one head succeeded after it.
    reconciled(50 * DAY, 600).await;
    adb::mark_unknown(ORBIT, "github.forbidden", ago(300))
        .await
        .unwrap();
    store((1, 1), "CI", false, vec![]).await;
    let all = shown(&app, Period::Day).await;
    let total = &series(&all, "total")["current"];
    assert_eq!(
        total["values"][23],
        Value::Null,
        "nobody looked for other jobs"
    );
    assert_eq!(total["reasons"], json!(["refused"]));
    assert_eq!(all["sources"]["github"]["status"], "partial");
    assert_eq!(all["sources"]["github"]["observed_at"], json!(ago(600)));
    assert_eq!(all["repositories"][0]["refusal_code"], "github.forbidden");

    reconciled(1500, 10).await;
    let all = shown(&app, Period::Day).await;
    let total = &series(&all, "total")["current"];
    assert_eq!(
        (&total["values"][23], &total["coverage"]),
        (&json!(0.0), &json!("complete"))
    );
    assert_eq!(all["repositories"][0]["refusal_code"], Value::Null);
}

#[laravel::test(app = crate::app::testing)]
async fn no_wait_at_all_in_a_refused_hour_is_not_known_to_be_the_longest(app: Application) {
    observed(&app).await;
    // Good until 08:42. One job began at once at 08:40, and one of another workflow waited.
    reconciled(50 * DAY, 2 * HOUR).await;
    let created = 2 * HOUR + 120;
    let at_once = ran(
        queued(1, "rust", "orbit-linux", created),
        0,
        60,
        BEAST,
        "success",
    );
    store((1, 1), "CI", false, vec![at_once]).await;
    let docs = ran(
        queued(2, "docs", "ubuntu-24.04", 10 * HOUR),
        0,
        60,
        HOSTED,
        "success",
    );
    store((2, 1), "Docs", false, vec![docs]).await;
    let waits = async || {
        let all = shown(&app, Period::Day).await;
        [
            series(&all, "longest").clone(),
            named(&all["workflows"], "CI")["longest_wait"].clone(),
            named(&all["runner_kinds"], "orbit-linux")["longest_wait"].clone(),
        ]
    };
    adb::mark_rate_limited(ORBIT, end(), "github.rate_limited", ago(HOUR))
        .await
        .unwrap();
    for wait in waits().await {
        assert_eq!(wait["current"]["values"][21], Value::Null, "{wait:#}");
        let gaps = wait["current"]["incomplete"].as_array().unwrap();
        let gap = gaps.iter().find(|gap| gap["first"] == 21).unwrap();
        assert_eq!(
            (&gap["coverage"], &gap["reasons"]),
            (&json!("gap"), &json!(["refused"]))
        );
        assert_eq!(wait["current"]["value"], Value::Null);
    }
    // In an hour that was observed it is zero.
    let all = shown(&app, Period::Day).await;
    assert_eq!(series(&all, "longest")["current"]["values"][13], 0.0);

    let waited = ran(
        queued(3, "nats", "orbit-linux", created),
        7,
        60,
        BEAST,
        "success",
    );
    store((3, 1), "CI", false, vec![waited]).await;
    for wait in waits().await {
        assert_eq!(wait["current"]["values"][21], 7.0);
        assert_eq!(wait["current"]["value"], 7.0);
        assert_eq!(wait["current"]["coverage"], "incomplete");
    }
    reconciled(3 * HOUR, 10).await;
    for wait in waits().await {
        assert_eq!(wait["current"]["coverage"], "complete");
    }
}

const CI: &str = include_str!("../../../../../contracts/insights-ci.json");
const JOBS: &str = include_str!("../../../../../contracts/ci-jobs.json");
const INVENTORY: &str = include_str!("../../../../../contracts/ci-inventory.json");

#[test]
fn the_wire_samples_of_ci_are_the_ones_in_the_docs_and_fit_the_schema() {
    let document: Value =
        serde_json::from_str(include_str!("../../../../../docs/openapi.json")).unwrap();
    let pages = [
        include_str!("../../../../../docs/api/insights/ci.mdx"),
        include_str!("../../../../../docs/api/github/ci-jobs.mdx"),
        include_str!("../../../../../docs/api/github/ci-inventory.mdx"),
    ];
    for ((path, sample), page) in [
        ("/api/v1/insights/ci", CI),
        ("/api/v1/ci/jobs", JOBS),
        ("/api/v1/ci/inventory", INVENTORY),
    ]
    .into_iter()
    .zip(pages)
    {
        assert!(page.contains(&format!("```json\n{sample}```")), "{path}");
        let sample: Value = serde_json::from_str(sample).unwrap();
        let answer = &document["paths"][path]["get"]["responses"]["200"]["content"];
        let answer = &answer["application/json"];
        assert_eq!(
            answer["examples"]["rate_limited"]["value"], sample,
            "{path}"
        );
    }
    let sample = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
    assert_fits("InsightsCi", &sample(CI)["data"]);
    let jobs = sample(JOBS);
    for job in jobs["data"].as_array().unwrap() {
        assert_fits("CiJob", job);
    }
    for repository in jobs["meta"]["repositories"].as_array().unwrap() {
        assert_fits("CiRepository", repository);
    }
    let inventory = sample(INVENTORY);
    for runner in inventory["data"]["repositories"][0]["runners"]
        .as_array()
        .unwrap()
    {
        assert_fits("CiInventoryRunner", runner);
    }
}

/// The values of a window add up to it, and so do the workflows, and the kinds of runner.
#[test]
fn the_wire_sample_of_ci_adds_up() {
    let number = |value: &Value| value.as_f64().unwrap_or(0.0);
    let sample: Value = serde_json::from_str(CI).unwrap();
    let data = &sample["data"];
    for (group, field) in [
        ("total", "jobs"),
        ("failed", "failed"),
        ("longest", "longest_wait"),
    ] {
        let longest = group == "longest";
        let add = |all: Vec<f64>| -> f64 {
            if longest {
                all.into_iter().fold(0.0, f64::max)
            } else {
                all.into_iter().sum()
            }
        };
        for window in ["current", "previous"] {
            let all = &series(data, group)[window];
            let values = all["values"].as_array().unwrap();
            assert_eq!(values.len(), 24);
            assert_eq!(
                add(values.iter().map(number).collect()),
                number(&all["value"])
            );
            for list in ["workflows", "runner_kinds"] {
                let found = data[list]["found"].as_array().unwrap().iter();
                let own = found.map(|one| number(&one[field][window]["value"]));
                assert_eq!(
                    add(own.collect()),
                    number(&all["value"]),
                    "{list} {field} {window}"
                );
            }
        }
    }
}
