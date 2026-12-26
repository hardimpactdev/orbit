//! The Actions client on synthetic GitHub answers: the token request, complete and incomplete page sets, decoded
//! runs and jobs, and each refusal.

use chrono::{TimeDelta, TimeZone, Utc};
use laravel::http::client::{self, Request, reqwest::StatusCode};
use serde_json::{Value, json};

use super::*;
use crate::github::tests::TEST_KEY;
use orbit_hub_test_support::github::store_app;

const API: &str = crate::github::DEFAULT_API;
const REPOSITORY: i64 = 1_486_801_149;
const INSTALLATION: i64 = 164_772_419;
const SOURCE: Source = Source {
    installation_id: INSTALLATION,
    repository_id: REPOSITORY,
};
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const MINT: &str = "api.github.com/app/installations/164772419/access_tokens";
const RUNS: &str = "api.github.com/repositories/1486801149/actions/runs?*";

fn mint_reply() -> Value {
    json!({
        "token": "ghs_actions",
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": {"actions": "read", "metadata": "read"},
        "repository_selection": "selected",
        "repositories": [{"id": REPOSITORY, "full_name": "hardimpactdev/orbit"}],
    })
}

fn run(id: i64, attempt: u32, status: &str, conclusion: Value) -> Value {
    json!({
        "id": id,
        "run_attempt": attempt,
        "repository": {"id": REPOSITORY},
        "workflow_id": 7,
        "name": "CI",
        "head_sha": SHA,
        "head_branch": "main",
        "event": "pull_request",
        "status": status,
        "conclusion": conclusion,
        "pull_requests": [{"number": 281}],
        "created_at": "2026-12-16T10:00:00Z",
        "updated_at": "2026-12-16T10:05:00Z",
        "run_started_at": "2026-12-16T10:00:05Z",
    })
}

fn job(id: i64, attempt: u32, status: &str, conclusion: Value, runner: (Value, Value)) -> Value {
    json!({
        "id": id,
        "run_id": 42,
        "run_attempt": attempt,
        "name": format!("job {id}"),
        "workflow_name": "CI",
        "head_sha": SHA,
        "labels": ["self-hosted", "linux"],
        "status": status,
        "conclusion": conclusion,
        "runner_id": runner.0,
        "runner_name": runner.1,
        "created_at": "2026-12-16T10:00:10Z",
        "started_at": "2026-12-16T10:00:20Z",
        "completed_at": null,
        "steps": [{"name": "secret step output never kept"}],
    })
}

fn queued_job(id: i64) -> Value {
    job(id, 1, "queued", Value::Null, (Value::Null, Value::Null))
}

fn jobs_page(total: usize, ids: std::ops::Range<i64>) -> Value {
    json!({"total_count": total, "jobs": ids.map(queued_job).collect::<Vec<_>>()})
}

/// A client whose token the read cache now holds, so later fakes answer only the reads.
async fn client() -> ActionsClient {
    store_app(TEST_KEY).await;
    let http = client::fake()
        .with(MINT, mint_reply())
        .prevent_stray_requests();
    let actions = ActionsClient::connect(API, SOURCE).await.expect("a client");
    drop(http);
    actions
}

#[laravel::test(app = crate::app::testing)]
async fn the_token_request_carries_only_actions_read_for_the_one_repository() {
    store_app(TEST_KEY).await;
    let http = client::fake()
        .with(MINT, mint_reply())
        .with(RUNS, json!({"total_count": 0, "workflow_runs": []}))
        .prevent_stray_requests();
    let actions = ActionsClient::connect(API, SOURCE).await.unwrap();
    assert!(!format!("{actions:?}").contains("ghs_actions"));
    actions.recent_runs(Utc::now()).await.unwrap();
    // The cached token is reused for the next client.
    ActionsClient::connect(API, SOURCE).await.unwrap();

    let sent = http.sent();
    let mints: Vec<&Request> = sent
        .iter()
        .filter(|r| r.url().contains("access_tokens"))
        .collect();
    assert_eq!(mints.len(), 1);
    assert_eq!(
        mints[0].json::<Value>().unwrap(),
        json!({"repository_ids": [REPOSITORY], "permissions": {"actions": "read"}})
    );
    assert!(
        mints[0]
            .header("authorization")
            .unwrap()
            .starts_with("Bearer ey")
    );
    http.assert_sent(|r| {
        r.url().contains("/repositories/1486801149/actions/runs?")
            && r.has_header("authorization", "Bearer ghs_actions")
    });
}

#[laravel::test(app = crate::app::testing)]
async fn a_token_wider_than_actions_read_or_for_more_repositories_is_refused() {
    store_app(TEST_KEY).await;
    let mut wider = mint_reply();
    wider["permissions"]["checks"] = json!("read");
    let mut more = mint_reply();
    more["repositories"] = json!([{"id": REPOSITORY}, {"id": 1}]);
    let http = client::fake()
        .with(MINT, client::sequence().push(wider).push(more))
        .prevent_stray_requests();
    for _ in 0..2 {
        assert_eq!(
            ActionsClient::connect(API, SOURCE).await.unwrap_err(),
            ReadError::Unavailable
        );
    }
    http.assert_sent_count(2);
}

#[laravel::test(app = crate::app::testing)]
async fn a_complete_multi_page_job_read_returns_every_job() {
    let actions = client().await;
    let http = client::fake()
        .with(
            "api.github.com/repositories/1486801149/actions/runs/42/attempts/1/jobs?*",
            client::sequence()
                .push(jobs_page(250, 1..101))
                .push(jobs_page(250, 101..201))
                .push(jobs_page(250, 201..251)),
        )
        .prevent_stray_requests();
    let jobs = actions.jobs(42, 1).await.unwrap();
    assert_eq!(jobs.len(), 250);
    assert_eq!(
        jobs.iter().map(|j| j.id).collect::<Vec<_>>(),
        (1..251).collect::<Vec<_>>()
    );
    http.assert_sent_count(3);
    http.assert_sent(|r| r.url().contains("per_page=100") && r.url().contains("page=3"));
}

#[laravel::test(app = crate::app::testing)]
async fn truncated_and_changing_job_pages_are_reported_incomplete() {
    let actions = client().await;
    let cases = [
        // Pages that run out before the count.
        (
            vec![jobs_page(150, 1..101), jobs_page(150, 0..0)],
            Incomplete::Truncated,
        ),
        // The count changes between pages.
        (
            vec![jobs_page(150, 1..101), jobs_page(151, 101..151)],
            Incomplete::Changed,
        ),
        // A job moves to the next page while it is read and repeats.
        (
            vec![jobs_page(150, 1..101), jobs_page(150, 100..150)],
            Incomplete::Changed,
        ),
        // More jobs than counted.
        (
            vec![jobs_page(120, 1..101), jobs_page(120, 101..131)],
            Incomplete::Changed,
        ),
        // A page over GitHub's size.
        (vec![jobs_page(150, 1..102)], Incomplete::Changed),
        // More jobs than the page bound.
        (
            (0..10)
                .map(|p| jobs_page(5000, p * 100 + 1..p * 100 + 101))
                .collect(),
            Incomplete::PageLimit,
        ),
    ];
    for (pages, reason) in cases {
        let sequence = pages
            .into_iter()
            .fold(client::sequence(), |sequence, page| sequence.push(page));
        let http = client::fake()
            .with("*/actions/runs/42/attempts/1/jobs?*", sequence)
            .prevent_stray_requests();
        assert_eq!(
            actions.jobs(42, 1).await,
            Err(ReadError::Incomplete(reason)),
            "{reason:?}"
        );
        drop(http);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn recent_discovery_that_changes_or_hits_its_bound_is_incomplete() {
    let actions = client().await;
    let page = |total: usize, ids: std::ops::Range<i64>| json!({"total_count": total, "workflow_runs": ids.map(|id| run(id, 1, "queued", Value::Null)).collect::<Vec<_>>()});
    let http = client::fake()
        .with(
            RUNS,
            client::sequence()
                .push(page(101, 1..101))
                .push(page(102, 101..102)),
        )
        .prevent_stray_requests();
    let since = Utc.with_ymd_and_hms(2026, 12, 15, 10, 0, 0).unwrap();
    assert_eq!(
        actions.recent_runs(since).await,
        Err(ReadError::Incomplete(Incomplete::Changed))
    );
    http.assert_sent(|r| r.url().contains("created=%3E%3D2026-12-15T10%3A00%3A00Z"));
    drop(http);

    let mut sequence = client::sequence();
    for p in 0..10 {
        sequence = sequence.push(page(2000, p * 100 + 1..p * 100 + 101));
    }
    let http = client::fake().with(RUNS, sequence).prevent_stray_requests();
    assert_eq!(
        actions.recent_runs(since).await,
        Err(ReadError::Incomplete(Incomplete::PageLimit))
    );
    http.assert_sent_count(10);
}

#[laravel::test(app = crate::app::testing)]
async fn active_discovery_reads_every_active_status_and_keeps_each_run_once() {
    let actions = client().await;
    let http = client::fake()
        .with(
            "*status=queued*",
            json!({"total_count": 1, "workflow_runs": [run(1, 1, "queued", Value::Null)]}),
        )
        .with(
            "*status=in_progress*",
            json!({"total_count": 2, "workflow_runs": [
                run(1, 1, "in_progress", Value::Null), run(2, 2, "in_progress", Value::Null)
            ]}),
        )
        .with(RUNS, json!({"total_count": 0, "workflow_runs": []}))
        .prevent_stray_requests();
    let runs = actions.active_runs().await.unwrap();
    assert_eq!(
        runs.iter().map(|r| (r.id, r.status)).collect::<Vec<_>>(),
        vec![(1, Status::InProgress), (2, Status::InProgress)]
    );
    http.assert_sent_count(5);
    for status in ["requested", "pending", "waiting", "queued", "in_progress"] {
        http.assert_sent(|r| r.url().contains(&format!("status={status}&")));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn queued_in_progress_assigned_skipped_cancelled_and_rerun_attempts_decode() {
    let actions = client().await;
    let http = client::fake()
        .with(
            "*/actions/runs/42/attempts/2/jobs?*",
            json!({"total_count": 5, "jobs": [
                job(1, 2, "queued", Value::Null, (json!(0), json!(""))),
                job(2, 2, "queued", Value::Null, (json!(9), json!("orbit-runner-1"))),
                job(3, 2, "in_progress", Value::Null, (json!(9), json!("orbit-runner-1"))),
                job(4, 2, "completed", json!("skipped"), (Value::Null, Value::Null)),
                job(5, 2, "completed", json!("cancelled"), (json!(9), json!("orbit-runner-1"))),
            ]}),
        )
        .with(
            "*/actions/runs/42/attempts/2",
            run(42, 2, "in_progress", Value::Null),
        )
        .with(
            "*/actions/runs/42",
            run(42, 2, "completed", json!("cancelled")),
        )
        .prevent_stray_requests();

    let attempt = actions.attempt(42, 2).await.unwrap();
    assert_eq!((attempt.attempt, attempt.status), (2, Status::InProgress));
    assert!(!attempt.completed());
    assert_eq!(attempt.pull_requests, vec![281]);
    let latest = actions.run(42).await.unwrap();
    assert!(latest.completed());
    assert_eq!(latest.conclusion, Some(Conclusion::Cancelled));

    let jobs = actions.jobs(42, 2).await.unwrap();
    let runner = Some(Runner {
        id: 9,
        name: "orbit-runner-1".into(),
    });
    let seen: Vec<_> = jobs
        .iter()
        .map(|j| (j.status, j.conclusion, j.runner.clone(), j.run_attempt))
        .collect();
    assert_eq!(
        seen,
        vec![
            (Status::Queued, None, None, 2),
            (Status::Queued, None, runner.clone(), 2),
            (Status::InProgress, None, runner.clone(), 2),
            (Status::Completed, Some(Conclusion::Skipped), None, 2),
            (Status::Completed, Some(Conclusion::Cancelled), runner, 2),
        ]
    );
    assert_eq!(jobs[0].labels, ["self-hosted", "linux"]);
    http.assert_sent_count(3);
}

#[laravel::test(app = crate::app::testing)]
async fn a_run_or_job_of_another_repository_or_attempt_fails_the_read() {
    let actions = client().await;
    let mut foreign = run(42, 1, "queued", Value::Null);
    foreign["repository"]["id"] = json!(1);
    let http = client::fake()
        .with("*/actions/runs/42/attempts/1/jobs?*", json!({"total_count": 1, "jobs": [job(1, 2, "queued", Value::Null, (Value::Null, Value::Null))]}))
        .with("*/actions/runs/42", foreign)
        .prevent_stray_requests();
    assert_eq!(actions.run(42).await, Err(ReadError::Unavailable));
    assert_eq!(actions.jobs(42, 1).await, Err(ReadError::Unavailable));
    drop(http);
}

#[test]
fn each_refusal_is_classified() {
    use laravel::http::client::reqwest::header::{HeaderMap, HeaderValue};
    let now = Utc.with_ymd_and_hms(2026, 12, 16, 12, 0, 0).unwrap();
    let headers = |pairs: &[(&'static str, &str)]| {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    };
    let classify = |status: u16, pairs: &[(&'static str, &str)], body: Value| {
        classify::refusal(
            StatusCode::from_u16(status).unwrap(),
            &headers(pairs),
            &body,
            now,
        )
    };
    let reset = now + TimeDelta::minutes(17);
    let limit = |kind, retry_at, stated| {
        Some(ReadError::RateLimited(RateLimit {
            kind,
            retry_at,
            stated,
        }))
    };

    assert_eq!(
        classify(200, &[("x-ratelimit-remaining", "0")], Value::Null),
        None
    );
    assert_eq!(
        classify(401, &[], json!({"message": "Bad credentials"})),
        Some(ReadError::NotAuthorized(Denial::Unauthenticated))
    );
    assert_eq!(
        classify(
            403,
            &[("x-ratelimit-remaining", "4999")],
            json!({"message": "Resource not accessible by integration"})
        ),
        Some(ReadError::NotAuthorized(Denial::Forbidden))
    );
    assert_eq!(
        classify(404, &[], Value::Null),
        Some(ReadError::NotAuthorized(Denial::NotFound))
    );
    // Primary: the budget is spent until the reset.
    let primary = [
        ("x-ratelimit-remaining", "0"),
        ("x-ratelimit-reset", &reset.timestamp().to_string()),
    ];
    assert_eq!(
        classify(403, &primary, json!({"message": "API rate limit exceeded"})),
        limit(RateLimitKind::Primary, reset, true)
    );
    assert_eq!(
        classify(429, &primary, Value::Null),
        limit(RateLimitKind::Primary, reset, true)
    );
    // A spent budget without a usable reset names no time: a minute, which the caller may lengthen.
    assert_eq!(
        classify(403, &[("x-ratelimit-remaining", "0")], Value::Null),
        limit(RateLimitKind::Primary, now + TimeDelta::seconds(60), false)
    );
    // Secondary: retry-after wins over everything; a named secondary limit or a bare 429 waits a minute.
    assert_eq!(
        classify(
            403,
            &[("retry-after", "30"), ("x-ratelimit-remaining", "0")],
            Value::Null
        ),
        limit(RateLimitKind::Secondary, now + TimeDelta::seconds(30), true)
    );
    assert_eq!(
        classify(
            403,
            &[("x-ratelimit-remaining", "12")],
            json!({"message": "You have exceeded a secondary rate limit. Please wait a few minutes before you try again."})
        ),
        limit(
            RateLimitKind::Secondary,
            now + TimeDelta::seconds(60),
            false
        )
    );
    assert_eq!(
        classify(429, &[], Value::Null),
        limit(
            RateLimitKind::Secondary,
            now + TimeDelta::seconds(60),
            false
        )
    );
    // Transient.
    for status in [500, 502, 503, 504] {
        assert_eq!(
            classify(status, &[], Value::Null),
            Some(ReadError::Unavailable),
            "{status}"
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn reads_report_authorization_rate_limits_and_5xx_from_github() {
    let actions = client().await;
    let reset = (Utc::now() + TimeDelta::minutes(10)).timestamp();
    let http = client::fake()
        .with(
            RUNS,
            client::sequence()
                .push(
                    client::response()
                        .status(401)
                        .json(json!({"message": "Bad credentials"})),
                )
                .push(
                    client::response()
                        .status(403)
                        .header("x-ratelimit-remaining", "0")
                        .header("x-ratelimit-reset", &reset.to_string()),
                )
                .push(client::response().status(429).header("retry-after", "45"))
                .push(503)
                .push(client::failed_connection()),
        )
        .prevent_stray_requests();
    let since = Utc::now();
    assert_eq!(
        actions.recent_runs(since).await,
        Err(ReadError::NotAuthorized(Denial::Unauthenticated))
    );
    match actions.recent_runs(since).await {
        Err(ReadError::RateLimited(RateLimit {
            kind: RateLimitKind::Primary,
            retry_at,
            stated: true,
        })) => {
            assert_eq!(retry_at.timestamp(), reset);
        }
        other => panic!("expected a primary limit, got {other:?}"),
    }
    // Reset the shared GitHub API quota ledger between distinct refusal scenarios so the next
    // synthetic response reaches the fake GitHub instead of being shed pre-flight.
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .clear_quotas();
    assert!(matches!(
        actions.recent_runs(since).await,
        Err(ReadError::RateLimited(RateLimit {
            kind: RateLimitKind::Secondary,
            ..
        }))
    ));
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .clear_quotas();
    assert_eq!(
        actions.recent_runs(since).await,
        Err(ReadError::Unavailable)
    );
    assert_eq!(
        actions.recent_runs(since).await,
        Err(ReadError::Unavailable)
    );
    drop(http);
}

#[laravel::test(app = crate::app::testing)]
async fn a_refused_or_limited_token_request_is_classified() {
    store_app(TEST_KEY).await;
    let http = client::fake()
        .with(
            MINT,
            client::sequence()
                .push(404)
                .push(422)
                .push(client::response().status(403).header("retry-after", "5"))
                .push(500),
        )
        .prevent_stray_requests();
    for expected in [
        ReadError::NotAuthorized(Denial::NotFound),
        ReadError::NotAuthorized(Denial::NotGranted),
    ] {
        assert_eq!(
            ActionsClient::connect(API, SOURCE).await.unwrap_err(),
            expected
        );
    }
    assert!(matches!(
        ActionsClient::connect(API, SOURCE).await,
        Err(ReadError::RateLimited(RateLimit {
            kind: RateLimitKind::Secondary,
            ..
        }))
    ));
    assert_eq!(
        ActionsClient::connect(API, SOURCE).await.unwrap_err(),
        ReadError::Unavailable
    );
    drop(http);
}

#[laravel::test(app = crate::app::testing)]
async fn without_an_app_the_read_is_not_authorized() {
    let http = client::fake().prevent_stray_requests();
    assert_eq!(
        ActionsClient::connect(API, SOURCE).await.unwrap_err(),
        ReadError::NotAuthorized(Denial::NoApp)
    );
    http.assert_nothing_sent();
}

#[test]
fn existing_read_grants_keep_their_scopes_and_actions_adds_only_its_own() {
    use crate::github::read_cache::Permission;
    let grant = |p: Permission| p.grant().into_iter().collect::<Vec<_>>();
    assert_eq!(
        grant(Permission::Contents),
        [("contents".into(), "read".into())]
    );
    assert_eq!(
        grant(Permission::Checks),
        [("checks".into(), "read".into())]
    );
    assert_eq!(
        grant(Permission::Actions),
        [("actions".into(), "read".into())]
    );
}

#[laravel::test(app = crate::app::testing)]
async fn the_checks_reader_still_reads_every_page_and_refuses_a_changing_count() {
    use crate::github::{Repository, checks::check_runs};
    let repository = Repository::parse("hardimpactdev/orbit").unwrap();
    let ci = json!({"name": "CI", "status": "completed", "conclusion": "success", "head_sha": SHA, "app": {"slug": "github-actions"}});
    let page = |total: usize, rows: usize| json!({"total_count": total, "check_runs": vec![ci.clone(); rows]});
    let http = client::fake()
        .with(
            "*/check-runs?*",
            client::sequence().push(page(150, 100)).push(page(150, 50)),
        )
        .prevent_stray_requests();
    assert_eq!(
        check_runs(API, "ghs_checks", &repository, SHA, "CI")
            .await
            .unwrap()
            .len(),
        150
    );
    drop(http);
    let http = client::fake()
        .with(
            "*/check-runs?*",
            client::sequence().push(page(150, 100)).push(page(151, 50)),
        )
        .prevent_stray_requests();
    assert_eq!(
        check_runs(API, "ghs_checks", &repository, SHA, "CI").await,
        Err(GitHubError::Unavailable)
    );
    drop(http);
}

const JOB_LOG: &str = "api.github.com/repositories/1486801149/actions/jobs/77/logs";

#[test]
fn a_split_error_marker_anchors_the_last_error_even_at_an_exact_line_boundary() {
    let failure = "test café ... FAILED\r\n##[error]exit 1\r\n";
    let log = format!("##[error]earlier\n{failure}cleanup\n");
    for split in 0..=log.len() {
        let mut tail = JobLogTail::new(failure.len());
        let (first, second) = log.as_bytes().split_at(split);
        tail.push(first);
        tail.push(second);
        assert_eq!(tail.finish(), failure, "split at byte {split}");
    }
}

#[test]
fn an_error_excerpt_is_bounded_after_redaction_even_without_a_final_newline() {
    let mut tail = JobLogTail::new(64);
    tail.push("TOKEN=x\n".repeat(10).as_bytes());
    tail.push(b"##[error]failed with TOKEN=synthetic");
    let excerpt = tail.finish();
    assert!(excerpt.len() <= 64);
    assert_eq!(
        excerpt,
        "TOKEN=[REDACTED]\n##[error]failed with TOKEN=[REDACTED]"
    );
}

#[test]
fn an_error_with_a_multiline_credential_hides_the_entire_value_and_cleanup() {
    let mut tail = JobLogTail::new(4096);
    let log = b"test failed\n##[error]TOKEN=\"synthetic first\nsecond\"\npost-job cleanup\n";
    for chunk in log.chunks(4) {
        tail.push(chunk);
    }
    let excerpt = tail.finish();
    assert!(!excerpt.contains("first"));
    assert!(!excerpt.contains("second"));
    assert!(!excerpt.contains("cleanup"));
    assert_eq!(excerpt, "test failed\n##[error]TOKEN=[REDACTED]\n");

    let mut incomplete = JobLogTail::new(4096);
    incomplete.push(b"##[error]TOKEN='synthetic unfinished");
    assert_eq!(incomplete.finish(), "##[error]TOKEN=[REDACTED]");
}

#[test]
fn an_error_with_a_long_credential_keeps_the_redacted_line() {
    for max in [32, 4096] {
        let mut tail = JobLogTail::new(max);
        let log = format!("##[error]TOKEN={}\ncleanup\n", "x".repeat(2 * max));
        for chunk in log.as_bytes().chunks(4) {
            tail.push(chunk);
        }
        assert_eq!(tail.finish(), "##[error]TOKEN=[REDACTED]\n");
    }

    for token in [
        "a-b_!".repeat(8192),
        format!("\"{}\"", "several words ".repeat(1024)),
    ] {
        let mut tail = JobLogTail::new(64);
        let log = format!("failed\n##[error]TOKEN={token} exit 1\ncleanup\n");
        tail.push(log.as_bytes());
        assert_eq!(tail.finish(), "failed\n##[error]TOKEN=[REDACTED] exit 1\n");
    }
}

#[test]
fn long_credentials_preserve_redaction_boundaries_in_error_excerpts() {
    let payload = "x".repeat(8192);
    let cases = [
        format!("##[error]Bearer {payload},PASSWORD=\"synthetic second\"\n"),
        format!("##[error]https://user:{payload}@host.test failed\n"),
        format!("##[error]eyJabcdefgh.eyJ{payload}.signature\n"),
    ];
    for (case, line) in cases.iter().enumerate() {
        let expected = orbit_redact::redact_credentials(line);
        assert!(expected.contains(orbit_redact::REDACTED));
        let log = format!("{line}post-job cleanup\n");
        for size in [4, log.len()] {
            let mut tail = JobLogTail::new(4096);
            for chunk in log.as_bytes().chunks(size) {
                tail.push(chunk);
            }
            let excerpt = tail.finish();
            assert!(!excerpt.contains("xxxxxxxx"));
            assert!(!excerpt.contains("synthetic") && !excerpt.contains("second"));
            assert!(excerpt == expected, "case {case}, chunk size {size}");
        }
    }
}

#[test]
fn an_error_line_must_fit_whole_after_redaction() {
    let expected = "##[error]TOKEN=[REDACTED]\n";
    let log = b"diagnostic\n##[error]TOKEN=synthetic_value_for_testing\ncleanup\n";
    let mut exact = JobLogTail::new(expected.len());
    exact.push(log);
    assert_eq!(exact.finish(), expected);

    let mut short = JobLogTail::new(expected.len() - 1);
    short.push(log);
    assert!(short.finish().is_empty());

    let mut oversized = JobLogTail::new(64);
    oversized.push(format!("##[error]{}\ncleanup\n", "long diagnostic ".repeat(100)).as_bytes());
    assert!(oversized.finish().is_empty());
}

#[test]
fn a_log_tail_keeps_whole_lines_of_the_end_and_redacts_credentials() {
    let log = "first line\nsecond line\nexport GITHUB_TOKEN=ghs_0123456789abcdefghij\nerror: lint failed\n";
    let mut tail = JobLogTail::new(60);
    tail.push(log.as_bytes());
    // The cut lands inside the second line, so the tail starts on the next whole line.
    assert_eq!(
        tail.finish(),
        "export GITHUB_TOKEN=[REDACTED]\nerror: lint failed\n"
    );
    // A log shorter than the tail is kept whole.
    assert_eq!(log_tail(b"ok\n", 60, 3), "ok\n");
    // Redaction that lengthens the text still keeps it within the bound, ending on the last line.
    let tokens = "TOKEN=x\n".repeat(512) + "error: last line\n";
    let tail = log_tail(tokens.as_bytes(), 4096, tokens.len());
    assert!(tail.len() <= 4096, "{}", tail.len());
    assert!(tail.starts_with("TOKEN=[REDACTED]\n") && tail.ends_with("error: last line\n"));
    // A last line longer than the bound keeps its end, on a character boundary.
    let long = "ü".repeat(100);
    let tail = log_tail(long.as_bytes(), 21, long.len());
    assert!(tail.len() <= 21 && tail.chars().all(|c| c == 'ü'), "{tail}");
    // Bytes cut mid-character are read lossily, never as an error.
    let cut = "ü\nend\n".as_bytes();
    assert_eq!(log_tail(&cut[1..], 60, cut.len()), "end\n");
}

#[laravel::test(app = crate::app::testing)]
async fn a_job_log_tail_is_bounded_redacted_and_refused_cleanly() {
    let actions = client().await;
    assert_eq!(
        actions.job_log_tail(0, 1024).await,
        Err(ReadError::Unavailable)
    );
    let mut log: String = (0..2000).map(|line| format!("step {line} ok\n")).collect();
    log.push_str("Authorization: Bearer ghs_secret_token_value_123\nerror: test failed\n");
    let http = client::fake()
        .with(
            JOB_LOG,
            client::sequence()
                .push(client::response().body(log.clone()))
                .push(client::response().body(log))
                .push(
                    client::response()
                        .status(404)
                        .json(json!({"message": "Not Found"})),
                )
                .push(client::response().status(410)),
        )
        .prevent_stray_requests();
    let tail = actions.job_log_tail(77, 200).await.unwrap();
    assert!(tail.len() <= 200, "{tail}");
    assert!(tail.starts_with("step "), "{tail}");
    assert!(tail.ends_with("error: test failed\n"), "{tail}");
    assert!(!tail.contains("ghs_secret"), "{tail}");
    assert!(tail.contains("[REDACTED]"), "{tail}");
    // A request past the bound is clamped to it.
    assert!(actions.job_log_tail(77, usize::MAX).await.unwrap().len() <= MAX_LOG_TAIL);
    assert_eq!(
        actions.job_log_tail(77, 200).await,
        Err(ReadError::NotAuthorized(Denial::NotFound))
    );
    assert_eq!(
        actions.job_log_tail(77, 200).await,
        Err(ReadError::NotAuthorized(Denial::NotFound))
    );
    http.assert_sent(|r| {
        r.url().contains("/actions/jobs/77/logs")
            && r.has_header("authorization", "Bearer ghs_actions")
    });
}

#[laravel::test(app = crate::app::testing)]
async fn a_job_log_tail_keeps_the_failure_before_post_job_cleanup() {
    let actions = client().await;
    let failure = "error[E0308]: mismatched types\n2026-12-22T12:00:00Z ##[error]Process completed with exit code 1.\n";
    let cleanup = "always(): upload artifacts\nPost job cleanup.\n".repeat(120);
    let log = format!("{}{failure}{cleanup}", "compiling dependency\n".repeat(300));
    let _http = client::fake()
        .with(JOB_LOG, client::response().body(log))
        .prevent_stray_requests();

    let tail = actions.job_log_tail(77, 4096).await.unwrap();
    assert!(tail.len() <= 4096);
    assert!(tail.ends_with(failure));
    assert!(tail.starts_with("compiling dependency\n"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_job_log_stops_downloading_at_its_limit() {
    let actions = client().await;
    let line = format!("{}\n", "x".repeat(1023));
    let mut log = line.repeat(LOG_DOWNLOAD_LIMIT / line.len() + 10);
    log.push_str("##[error]never read\n");
    let failure = "test failed\n##[error]exit 1\n";
    let anchored = format!("{failure}{log}");
    let _http = client::fake()
        .with(
            JOB_LOG,
            client::sequence()
                .push(client::response().body(log))
                .push(client::response().body(anchored)),
        )
        .prevent_stray_requests();
    let tail = actions.job_log_tail(77, 4096).await.unwrap();
    assert!(
        tail.starts_with("[The log passed 8 MiB: this is the end of its first 8 MiB.]\n"),
        "{tail}"
    );
    assert!(!tail.contains("never read"));
    assert_eq!(actions.job_log_tail(77, 4096).await.unwrap(), failure);
}

#[test]
fn an_error_excerpt_preserves_panic_head_above_a_long_backtrace() {
    let mut log = String::new();
    log.push_str("compiling crate\n");
    log.push_str("test vm_stream::tests::displaced_viewer ... FAILED\n");
    log.push_str("thread 'tokio-rt-worker' panicked at crates/conn-panel/src/vm.rs:194:17:\n");
    log.push_str("assertion `left == right` failed: TOKEN=synthetic_secret_value\n");
    log.push_str("stack backtrace:\n");
    for frame in 0..90 {
        log.push_str(&format!(
            "  {frame:2}: 0x0000000104a0{frame:04x} - conn_panel::frame_{frame}::very_long_symbol_name_padding_for_backtrace\n"
        ));
    }
    log.push_str("##[error]Process completed with exit code 100.\n");
    log.push_str("Post job cleanup.\n");

    let mut tail = JobLogTail::new(4096);
    for chunk in log.as_bytes().chunks(512) {
        tail.push(chunk);
    }
    let excerpt = tail.finish();
    assert!(excerpt.len() <= 4096, "len={}", excerpt.len());
    assert!(
        excerpt.contains("panicked at crates/conn-panel/src/vm.rs:194:17:"),
        "missing panic head:\n{excerpt}"
    );
    assert!(
        excerpt.contains("assertion `left == right` failed: TOKEN=[REDACTED]"),
        "missing redacted assertion:\n{excerpt}"
    );
    assert!(!excerpt.contains("synthetic_secret_value"));
    assert!(
        excerpt.contains("... [backtrace omitted] ..."),
        "missing omission marker:\n{excerpt}"
    );
    assert!(
        excerpt.ends_with("##[error]Process completed with exit code 100.\n"),
        "missing error tail:\n{excerpt}"
    );
    assert!(!excerpt.contains("Post job cleanup."));
}

/// `log` as GitHub returns it, with a timestamp before every line, read as a red CI brief reads it.
fn brief_excerpt(log: &str) -> String {
    let mut tail = JobLogTail::new(4096 - 512);
    for line in log.lines() {
        tail.push(format!("2026-12-26T10:00:00.1234567Z {line}\n").as_bytes());
    }
    let excerpt = tail.finish();
    assert!(excerpt.len() <= 4096 - 512, "len={}", excerpt.len());
    assert!(
        excerpt.lines().all(|line| line.starts_with("2026-12-26T")
            || line.is_empty()
            || line.starts_with("... [")),
        "cut inside a line:\n{excerpt}"
    );
    excerpt
}

fn passing_targets(bytes: usize) -> String {
    let line = "test später::another_case ... ok\n";
    line.repeat(bytes / line.len())
}

#[test]
fn an_early_failure_survives_summaries_and_over_32_kib_of_later_targets() {
    // With timestamps, about 76 and 115 KiB of the 128 KiB window.
    for later in [40 * 1024, 60 * 1024] {
        let log = format!(
            "running 2 tests\n\nfailures:\n\n---- vm::tests::early_failure stdout ----\n\n\
             thread 'worker' (4242) panicked at crates/vm/src/lib.rs:194:17:\n\
             assertion `left == right` failed: TOKEN=synthetic_secret_value\n  left: 1\n right: 2\n\n\n\
             failures:\n    vm::tests::early_failure\n\ntest result: FAILED. 1 passed; 1 failed\n\n\
             {}error: 1 target failed:\n    `-p vm --lib`\n##[error]Process completed with exit code 101.\nPost job cleanup.\n",
            passing_targets(later)
        );
        let excerpt = brief_excerpt(&log);
        for kept in [
            "Z ---- vm::tests::early_failure stdout ----\n",
            "panicked at crates/vm/src/lib.rs:194:17:\n",
            "assertion `left == right` failed: TOKEN=[REDACTED]\n",
            " right: 2\n",
            "    vm::tests::early_failure\n",
            "`-p vm --lib`\n",
        ] {
            assert!(excerpt.contains(kept), "missing {kept:?}:\n{excerpt}");
        }
        assert!(excerpt.starts_with("2026-12-26T10:00:00.1234567Z ---- vm::"));
        assert!(excerpt.ends_with("##[error]Process completed with exit code 101.\n"));
        assert!(!excerpt.contains("synthetic_secret_value"));
    }
}

#[test]
fn a_long_line_above_a_panic_gives_way_to_the_panic_and_its_message() {
    let frames: String = (0..90)
        .map(|frame| {
            format!("  {frame:2}: vm::frame_{frame}::a_long_symbol_name_that_pads_the_backtrace\n")
        })
        .collect();
    let summary = format!(
        "\nfailures:\n    vm::early\n\ntest result: FAILED. 0 passed; 1 failed\n{}",
        passing_targets(40 * 1024)
    );
    let panic = "thread 'vm::early' panicked at crates/vm/src/lib.rs:194:17:\n";
    let assertion = "assertion `left == right` failed: TOKEN=synthetic_secret_value\n";
    let excerpt = |dump: usize, message: &str, later: &str| {
        let excerpt = brief_excerpt(&format!(
            "---- vm::early stdout ----\nresponse: {}\n{panic}{message}{later}##[error]Process completed with exit code 101.\n",
            "ü".repeat(dump / 2)
        ));
        assert!(
            excerpt.contains(&format!("Z {panic}")),
            "dump {dump}:\n{excerpt}"
        );
        assert!(excerpt.ends_with("##[error]Process completed with exit code 101.\n"));
        assert!(!excerpt.contains("synthetic_secret_value"));
        excerpt
    };
    // Alone past the head's budget, past it only with the panic, and past it only with the message.
    for dump in [40_000, 2200, 2050, 1950] {
        for later in [&frames, &summary] {
            let excerpt = excerpt(dump, assertion, later);
            assert!(
                excerpt.contains("Z assertion `left == right` failed: TOKEN=[REDACTED]\n"),
                "dump {dump}:\n{excerpt}"
            );
            assert!(!excerpt.contains("response: "), "dump {dump}:\n{excerpt}");
        }
    }
    // A tail that starts inside the long line still holds the whole failure.
    let cut = format!("response\n{panic}{assertion}");
    assert_eq!(first_failure_start(&cut, 4), Some(9));
    // A line that fits stays, and a message that can never fit leaves the panic's location.
    assert!(excerpt(200, assertion, &summary).contains("Z response: ü"));
    excerpt(
        200,
        &format!("assertion failed: {}\n", "why ".repeat(2000)),
        &summary,
    );
}

#[test]
fn a_diagnostic_line_is_chosen_by_kind_before_position() {
    let summary = "FAILURES:\nfailures:\n    a::b\ntest result: FAILED. 0 passed; 1 failed\n";
    for cause in [
        "thread 'a::b' panicked at src/a.rs:1:2:\n",
        "assertion failed: ready\n",
        "error[E0308]: mismatched types\n",
        "        FAIL [   0.005s] a a::b\n",
        "Traceback (most recent call last):\n",
    ] {
        let log = format!("start\n{cause}{summary}");
        assert_eq!(diagnostic_line_start(&log), Some(6), "{cause}");
    }
    // The list of failed names says more than the result line, and either is better than nothing.
    assert_eq!(diagnostic_line_start(summary), Some(10));
    assert_eq!(diagnostic_line_start("ok\ntest result: FAILED.\n"), Some(3));
    assert_eq!(diagnostic_line_start("ok\n"), None);
}

#[test]
fn failures_together_at_the_end_are_not_cut_for_an_earlier_one() {
    let mut recap = String::from("==> failure recap\n");
    for target in 0..4 {
        recap.push_str(&format!(
            "FAILED crate-{target} (lib), exit 101\n  thread 'tests::case_{target}' panicked at src/case_{target}.rs:1:2:\n  \
             assertion `left == right` failed: {}\n    left: 1\n   right: 2\n",
            "why ".repeat(60)
        ));
    }
    let log = format!(
        "---- tests::case_3 stdout ----\nthread 'tests::case_3' panicked at src/case_3.rs:1:2:\nassertion failed\n{}{recap}\
         ==> 4 test target(s) failed in 9.0s\n##[error]Process completed with exit code 1.\n",
        passing_targets(8 * 1024)
    );
    let excerpt = brief_excerpt(&log);
    for target in 0..4 {
        assert!(
            excerpt.contains(&format!("FAILED crate-{target} (lib)")),
            "{excerpt}"
        );
        assert!(
            excerpt.contains(&format!("panicked at src/case_{target}.rs:1:2:")),
            "{excerpt}"
        );
    }
}

#[test]
fn a_gpui_recap_exposes_no_quoted_credential() {
    // What conn/apps/gpui/scripts/run-tests-parallel.py prints; its unit tests assert the same recap.
    let output = format!(
        "---- config::matches stdout ----\n\nthread 'config::matches' panicked at src/config.rs:1:2:\n\
         assertion failed: TOKEN=\"{}\"\nTOKEN=\"synthetic_second\"\n",
        "synthetic words ".repeat(40)
    );
    let recap = "==> failure recap (full output above)\n\
                 FAILED conn-app (bin) (exit 101)\n  \
                 thread 'config::matches' panicked at src/config.rs:1:2:\n  \
                 assertion failed: TOKEN=[REDACTED]\n  \
                 TOKEN=[REDACTED]\n\
                 ==> 1 test target(s) failed in 9.0s\n";
    for later in [0, 8 * 1024] {
        let excerpt = brief_excerpt(&format!(
            "{output}{}{recap}##[error]Process completed with exit code 1.\n",
            passing_targets(later)
        ));
        assert!(!excerpt.contains("synthetic"), "{excerpt}");
        for line in recap.lines() {
            assert!(excerpt.contains(&format!("Z {line}\n")), "{excerpt}");
        }
    }
}

#[test]
fn markerless_log_tail_redacts_credentials_crossing_the_tail_boundary() {
    // No trailing newline after the secret line: slicing the raw tail to 50 bytes lands in the
    // middle of `Bearer ...`, which would drop the prefix and leak the token suffix if sliced
    // before redacting. Redacting the kept window first scrubs the full token before slicing.
    let log = "prefix line\nAuthorization: Bearer synthetic_boundary_token_value_1234567890";
    assert!(log.len() > 50);

    let mut tail = JobLogTail::new(50);
    tail.push(log.as_bytes());
    let excerpt = tail.finish();
    assert!(excerpt.len() <= 50, "len={}", excerpt.len());
    assert!(
        !excerpt.contains("synthetic_boundary_token_value_1234567890")
            && !excerpt.contains("1234567890"),
        "secret leaked across tail cut:\n{excerpt}"
    );
    assert!(
        excerpt.contains("Authorization: [REDACTED]"),
        "expected redacted authorization line:\n{excerpt}"
    );
}
