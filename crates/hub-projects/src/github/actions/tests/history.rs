//! Exercise the real history scan and SQLite cache against synthetic GitHub responses.

use orbit_extension::ci::{FailureHistoryQuery, FailureSignature, HistoryGap};
use orbit_proto::instance_check::Commit;
use std::collections::BTreeSet;

use super::*;
use crate::db;

fn query() -> FailureHistoryQuery {
    FailureHistoryQuery {
        run: 42,
        workflow: 7,
        base_branch: "main".into(),
        pull_request: 61,
        head_branch: "task-61".into(),
        head: Commit::parse(HEAD).unwrap(),
        signatures: vec![FailureSignature {
            workflow: 7,
            job: "Rust tests (hub)".into(),
            platform: "linux".into(),
            suite: "probe".into(),
            identity: "tests::wanted".into(),
        }],
        since: Utc::now() - TimeDelta::hours(24),
    }
}

fn peer(id: i64) -> Value {
    let mut row = run(id, 1, "completed", json!("failure"));
    row["head_branch"] = json!("peer");
    row["created_at"] = json!(Utc::now() - TimeDelta::minutes(2));
    row
}

fn listing(runs: &[Value]) -> client::HttpFake {
    client::fake().with(
        RUNS,
        json!({"total_count": runs.len(), "workflow_runs": runs}),
    )
}

fn jobs(id: i64) -> Value {
    let mut job = red_job(id * 10, 1, "Rust tests (hub-2)");
    job["head_sha"] = json!(SHA);
    job["run_id"] = json!(id);
    jobs_of(&[job])
}

fn log(test: &str) -> String {
    format!(
        "GITHUB_TOKEN=ghs_syntheticprivatevalue\nFAIL [   0.010s] probe tests::{test}\nSummary [   1.000s] 8 tests run: 7 passed, 1 failed, 0 skipped\n##[error]Process completed with exit code 100.\n"
    )
}

fn busy() -> client::HttpFake {
    let mut http = listing(&(100..165).map(peer).collect::<Vec<_>>())
        .with("*/artifacts?*", json!({"total_count":0, "artifacts":[]}));
    for id in 100..165 {
        let test = if id == 100 { "wanted" } else { "other" };
        http = http
            .with(&format!("*/runs/{id}/attempts/1/jobs?*"), jobs(id))
            .with(
                &format!("*/jobs/{id}0/logs"),
                client::response().body(log(test)),
            );
    }
    http.prevent_stray_requests()
}

fn reads(http: &client::HttpFake) -> (usize, usize, usize) {
    let sent = http.sent();
    let count = |path: &str| sent.iter().filter(|r| r.url().contains(path)).count();
    (count("/attempts/"), count("/logs"), count("/artifacts?"))
}

#[laravel::test(app = crate::app::testing)]
async fn warm_history_exceeds_both_cold_limits_but_still_bounds_scopes() {
    let actions = client().await;
    let mut query = query();
    for (expected, complete) in [((60, 40, 0), false), ((5, 25, 1), true), ((0, 0, 1), true)] {
        let http = busy();
        let history = failures::search(&actions, &orbit(), &query).await.unwrap();
        assert_eq!(reads(&http), expected);
        assert_eq!(history.complete, complete);
        if complete {
            assert!(history.gaps.is_empty());
            assert_eq!(history.peers.len(), 1);
            assert_eq!(history.peers[0].job, 1000);
            assert_eq!(history.peers[0].pull_request, Some(281));
        } else {
            assert_eq!(
                history.gaps,
                BTreeSet::from([HistoryGap::AttemptLimit(60), HistoryGap::LogLimit(40)])
            );
        }
    }
    // A different query must see every cached failure, including ones the first query did not want.
    query.signatures[0].identity = "tests::other".into();
    let http = busy();
    let history = failures::search(&actions, &orbit(), &query).await.unwrap();
    assert!(!history.complete);
    assert_eq!(history.gaps, BTreeSet::from([HistoryGap::ScopeLimit(40)]));
    assert_eq!(reads(&http), (0, 0, 40));
    let rows = db::sql("SELECT payload FROM github_failure_history")
        .unwrap()
        .select()
        .await
        .unwrap();
    assert_eq!(rows.len(), 130);
    for row in rows {
        let data = row.try_get::<String>(0).unwrap();
        for forbidden in [
            "syntheticprivatevalue",
            "GITHUB_TOKEN",
            "##[error]",
            "Nextest and doctests",
            "ghs_actions",
        ] {
            assert!(!data.contains(forbidden));
        }
    }
}

#[laravel::test(app = crate::app::testing)]
async fn base_match_precedes_newer_peers_and_is_not_a_full_scan() {
    let actions = client().await;
    let mut base = peer(80);
    base["event"] = json!("push");
    base["head_branch"] = json!("main");
    base["created_at"] = json!(Utc::now() - TimeDelta::hours(2));
    let mut runs: Vec<_> = (100..165).map(peer).collect();
    runs.push(base);
    let http = listing(&runs)
        .with("*/runs/80/attempts/1/jobs?*", jobs(80))
        .with("*/jobs/800/logs", client::response().body(log("wanted")))
        .prevent_stray_requests();
    let history = failures::search(&actions, &orbit(), &query())
        .await
        .unwrap();
    assert_eq!(reads(&http), (1, 1, 0));
    assert!(!history.complete);
    assert_eq!(history.gaps, BTreeSet::from([HistoryGap::BaseMatched]));
    assert_eq!(history.base_jobs, [800]);
    assert_eq!(history.peers[0].pull_request, None);
}

#[laravel::test(app = crate::app::testing)]
async fn only_completed_attempts_and_complete_parses_survive_and_expire() {
    let actions = client().await;
    let mut working = peer(50);
    working["status"] = json!("in_progress");
    working["conclusion"] = Value::Null;
    {
        let http = listing(&[working]).prevent_stray_requests();
        let history = failures::search(&actions, &orbit(), &query())
            .await
            .unwrap();
        assert!(history.complete);
        assert_eq!(reads(&http), (0, 0, 0));
    }
    for (response, gap, attempts) in [
        (client::response().status(502), Some(HistoryGap::GitHub), 1),
        (
            client::response().body(log("wanted").replace("1 failed", "2 failed")),
            Some(HistoryGap::ShortLog),
            0,
        ),
        (client::response().body(log("other")), None, 0),
    ] {
        let http = listing(&[peer(50)])
            .with("*/runs/50/attempts/1/jobs?*", jobs(50))
            .with("*/jobs/500/logs", response)
            .prevent_stray_requests();
        let history = failures::search(&actions, &orbit(), &query())
            .await
            .unwrap();
        assert_eq!(history.complete, gap.is_none());
        assert_eq!(history.gaps, gap.into_iter().collect());
        assert_eq!(reads(&http), (attempts, 1, 0));
    }
    for statement in [
        "UPDATE github_failure_history SET parser_version = 0",
        "UPDATE github_failure_history SET cached_at = 0",
    ] {
        db::sql(statement).unwrap().statement().await.unwrap();
        let http = listing(&[peer(50)])
            .with("*/runs/50/attempts/1/jobs?*", jobs(50))
            .with("*/jobs/500/logs", client::response().body(log("wanted")))
            .with("*/artifacts?*", client::response().status(502))
            .prevent_stray_requests();
        let history = failures::search(&actions, &orbit(), &query())
            .await
            .unwrap();
        assert!(!history.complete);
        assert_eq!(history.gaps, BTreeSet::from([HistoryGap::GitHub]));
        assert_eq!(reads(&http), (1, 1, 1));
    }
    assert_eq!(
        db::sql("SELECT COUNT(*) FROM github_failure_history")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap()
            .try_get::<i64>(0)
            .unwrap(),
        2
    );
}

#[laravel::test(app = crate::app::testing)]
async fn earlier_attempts_are_verified_once_and_an_unfinished_listing_is_retried() {
    let actions = client().await;
    let mut latest = peer(50);
    latest["run_attempt"] = json!(2);
    latest["conclusion"] = json!("success");
    let runs = [latest];
    let mut unfinished = jobs(50);
    unfinished["jobs"][0]["status"] = json!("in_progress");
    unfinished["jobs"][0]["conclusion"] = Value::Null;
    {
        let http = listing(&runs)
            .with("*/runs/50/attempts/1", peer(50))
            .with("*/runs/50/attempts/1/jobs?*", unfinished)
            .prevent_stray_requests();
        let history = failures::search(&actions, &orbit(), &query())
            .await
            .unwrap();
        assert!(!history.complete);
        assert_eq!(history.gaps, BTreeSet::from([HistoryGap::GitHub]));
        assert_eq!(reads(&http), (2, 0, 0));
    }
    for expected in [(2, 1, 1), (0, 0, 1)] {
        let http = listing(&runs)
            .with("*/runs/50/attempts/1", peer(50))
            .with("*/runs/50/attempts/1/jobs?*", jobs(50))
            .with("*/jobs/500/logs", client::response().body(log("wanted")))
            .with("*/artifacts?*", json!({"total_count":0, "artifacts":[]}))
            .prevent_stray_requests();
        let history = failures::search(&actions, &orbit(), &query())
            .await
            .unwrap();
        assert!(history.complete);
        assert_eq!(history.peers[0].attempt, 1);
        assert_eq!(reads(&http), expected);
    }
}
