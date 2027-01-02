//! The Actions client on synthetic GitHub answers: the token request, complete and incomplete page sets, decoded
//! runs and jobs, and each refusal.

mod history;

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
async fn repository_clients_reuse_access_but_still_verify_the_repository_name() {
    store_app(TEST_KEY).await;
    let repo = Repository::parse("a/shop").unwrap();
    let http = client::fake()
        .with("*/repos/a/shop/installation", json!({"id": INSTALLATION}))
        .with(MINT, mint_reply())
        .with(
            "*/repositories/1486801149",
            client::sequence()
                .push(json!({"id": REPOSITORY, "full_name": "a/shop"}))
                .push(json!({"id": REPOSITORY, "full_name": "a/other"})),
        )
        .prevent_stray_requests();
    repository_client(API, &repo, REPOSITORY).await.unwrap();
    assert_eq!(
        repository_client(API, &repo, REPOSITORY).await.unwrap_err(),
        ReadError::Unavailable
    );
    http.assert_sent_count(4);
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
                .push(500)
                .push(client::response().status(403).header("retry-after", "5")),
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
    // The same grant is refused locally until the installation changes.
    assert_eq!(
        ActionsClient::connect(API, SOURCE).await.unwrap_err(),
        ReadError::NotAuthorized(Denial::NotGranted)
    );
    http.assert_sent_count(2);
    super::super::read_cache::resolve()
        .await
        .unwrap()
        .forget_source(INSTALLATION, REPOSITORY);
    assert_eq!(
        ActionsClient::connect(API, SOURCE).await.unwrap_err(),
        ReadError::Unavailable
    );
    assert!(matches!(
        ActionsClient::connect(API, SOURCE).await,
        Err(ReadError::RateLimited(RateLimit {
            kind: RateLimitKind::Secondary,
            ..
        }))
    ));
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

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const ORBIT_RUNS: &str = "api.github.com/repositories/1486801149/actions/runs";

fn orbit() -> Repository {
    Repository::parse("hardimpactdev/orbit").unwrap()
}

/// Run 42 of the Orbit pull request 61 at `HEAD`.
fn pull_run(attempt: u32) -> Value {
    let mut run = run(42, attempt, "completed", json!("failure"));
    run["path"] = json!(".github/workflows/ci.yml");
    run["head_sha"] = json!(HEAD);
    run["head_branch"] = json!("task-61");
    run["pull_requests"] = json!([{"number": 61}]);
    run
}

fn red_job(id: i64, attempt: u32, name: &str) -> Value {
    let mut job = job(
        id,
        attempt,
        "completed",
        json!("failure"),
        (json!(3), json!("r")),
    );
    job["name"] = json!(name);
    job["head_sha"] = json!(HEAD);
    job["labels"] = json!(["ubuntu-24.04"]);
    job["completed_at"] = json!(Utc::now());
    job["steps"] = json!([
        {"name": "Set up job", "conclusion": "success"},
        {"name": "Run actions/checkout@v7", "conclusion": "success"},
        {"name": "Nextest and doctests", "conclusion": "failure"},
    ]);
    job
}

fn jobs_of(jobs: &[Value]) -> Value {
    json!({"total_count": jobs.len(), "jobs": jobs})
}

fn scope_json(attempt: u32) -> Value {
    json!({
        "version": 1, "repository": "hardimpactdev/orbit", "workflow": ".github/workflows/ci.yml",
        "run": 42, "attempt": attempt, "pull_request": 61, "base": SHA, "head": HEAD, "merge": SHA, "tree": SHA,
        "paths": ["docs/index.mdx"], "complete": true, "direct": [], "related": [],
        "aggregate": "Required checks", "contributors": ["Docs"],
        "suites": [{"job": "Docs", "suite": "unittest", "prefix": "test_check."}],
        "known": ["conn-panel-device"],
    })
}

/// `scope` as GitHub packs an artifact's one file.
fn packed(name: &str, scope: &Value) -> Vec<u8> {
    use std::io::Write as _;
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    archive
        .start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    archive.write_all(scope.to_string().as_bytes()).unwrap();
    archive.finish().unwrap().into_inner()
}

fn artifact(id: i64, name: &str, run: i64) -> Value {
    json!({"id": id, "name": name, "size_in_bytes": 600, "expired": false,
           "workflow_run": {"id": run, "head_sha": HEAD}})
}

/// The answers for one read of run 42 on Orbit: its jobs, their logs by job ID and its artifacts.
fn orbit_api(
    runs: client::Sequence,
    attempt: u32,
    jobs: &[Value],
    logs: &[(i64, String)],
    artifacts: &[Value],
    scope: Vec<u8>,
) -> client::HttpFake {
    let mut http = client::fake()
        .with(
            "api.github.com/repos/hardimpactdev/orbit/installation",
            json!({"id": INSTALLATION, "app_id": 77, "app_slug": "orbit-acme"}),
        )
        .with(MINT, mint_reply())
        .with(
            "api.github.com/repositories/1486801149",
            json!({"id": REPOSITORY, "full_name": "hardimpactdev/orbit"}),
        )
        .with(&format!("{ORBIT_RUNS}/42"), runs)
        .with(
            &format!("{ORBIT_RUNS}/42/attempts/{attempt}/jobs?*"),
            jobs_of(jobs),
        )
        .with(
            &format!("{ORBIT_RUNS}/42/artifacts?*"),
            json!({"total_count": artifacts.len(), "artifacts": artifacts}),
        )
        .with(
            "api.github.com/repositories/1486801149/actions/artifacts/9/zip",
            client::response().body(scope),
        );
    for (id, log) in logs {
        http = http.with(
            &format!("api.github.com/repositories/1486801149/actions/jobs/{id}/logs"),
            client::response().body(log.clone()),
        );
    }
    http.prevent_stray_requests()
}

fn check(job: u64, name: &str) -> orbit_extension::ci::FailedCheckRun {
    orbit_extension::ci::FailedCheckRun {
        job,
        name: name.into(),
        conclusion: "failure".into(),
    }
}

/// Which tests failed is read from every failed job of the exact attempt, with no run, job or shard number in the
/// identity, and evidence of another attempt, head or job is refused.
#[laravel::test(app = crate::app::testing)]
async fn failed_job_signature_is_attempt_bound() {
    store_app(TEST_KEY).await;
    let failed = |package: &str, test: &str| {
        format!(
            "2026-12-27T10:00:00.1Z \u{1b}[31m        FAIL\u{1b}[0m [   0.412s] ( 7/90) {package} {test}\n\
             2026-12-27T10:00:01.1Z Summary [  9.000s] 90 tests run: 89 passed, 1 failed, 0 skipped\n\
             2026-12-27T10:00:02.1Z GITHUB_TOKEN=ghs_syntheticprivatevalue\n\
             2026-12-27T10:00:02.2Z ##[error]Process completed with exit code 100.\n"
        )
    };
    // Four failed jobs, one more than a brief quotes; two shards of one job fail in different tests.
    let names = [
        "Rust tests (hub-1)",
        "Rust tests (hub-3)",
        "Rust tests (ext)",
        "Docs",
    ];
    let read = async |first_id: i64, attempt: u32| {
        let ids: Vec<i64> = (first_id..first_id + 4).collect();
        let jobs: Vec<Value> = ids
            .iter()
            .zip(names)
            .map(|(id, name)| red_job(*id, attempt, name))
            .collect();
        let logs = [
            (ids[0], failed("orbit-hub", "api::a")),
            (ids[1], failed("orbit-hub", "api::b")),
            (ids[2], failed("orbit-ext-tasks", "queue::c")),
            // Only an exit code: no identity to compare.
            (
                ids[3],
                "##[error]Process completed with exit code 1.\n".into(),
            ),
        ];
        let runs = client::sequence()
            .push(pull_run(attempt))
            .push(pull_run(attempt));
        // The rerun of failed jobs keeps the plan of attempt 1.
        let artifacts = [artifact(9, "ci-scope-v1-attempt-1", 42)];
        let _http = orbit_api(
            runs,
            attempt,
            &jobs,
            &logs,
            &artifacts,
            packed("scope.json", &scope_json(1)),
        );
        let checks: Vec<_> = ids
            .iter()
            .zip(names)
            .map(|(id, name)| check(u64::try_from(*id).unwrap(), name))
            .collect();
        failures::attempt(API, &orbit(), REPOSITORY, HEAD, 42, &checks)
            .await
            .unwrap()
    };
    let first = read(100, 1).await;
    let second = read(200, 2).await;
    assert_eq!((first.run, first.attempt, second.attempt), (42, 1, 2));
    assert!(first.completed);
    assert_eq!(first.scope.as_ref().unwrap().pull_request, 61);
    assert_eq!(second.scope, first.scope);
    let signatures = |read: &orbit_extension::ci::FailedAttempt| {
        read.jobs
            .iter()
            .flat_map(|job| job.failures.iter().map(|failure| failure.signature.clone()))
            .collect::<Vec<_>>()
    };
    let found = signatures(&first);
    assert_eq!(found, signatures(&second), "the identity survives a rerun");
    assert_eq!(found.len(), 3);
    assert_eq!(
        (
            found[0].job.as_str(),
            found[0].platform.as_str(),
            found[0].suite.as_str()
        ),
        ("Rust tests (hub)", "linux", "orbit-hub")
    );
    assert_eq!(found[0].job, found[1].job);
    assert_ne!(found[0], found[1], "two tests of one job are two failures");
    assert!(
        first.jobs[..3]
            .iter()
            .all(|job| job.complete && !job.before_checkout)
    );
    assert!(!first.jobs[3].complete && first.jobs[3].failures.is_empty());
    assert!(!format!("{first:?}").contains("syntheticprivatevalue"));

    // Another head, a rerun during the read, a job of another attempt, a copied name and another conclusion.
    let log = [(100, failed("orbit-hub", "api::a"))];
    let job = [red_job(100, 1, names[0])];
    let scope = packed("scope.json", &scope_json(1));
    let refused = async |runs: client::Sequence, head: &str, wanted| {
        let _http = orbit_api(runs, 1, &job, &log, &[], scope.clone());
        failures::attempt(API, &orbit(), REPOSITORY, head, 42, &[wanted]).await
    };
    let same = || client::sequence().push(pull_run(1)).push(pull_run(1));
    let mut cancelled = check(100, names[0]);
    cancelled.conclusion = "cancelled".into();
    for (runs, head, wanted) in [
        (same(), SHA, check(100, names[0])),
        (
            client::sequence().push(pull_run(1)).push(pull_run(2)),
            HEAD,
            check(100, names[0]),
        ),
        (same(), HEAD, check(101, names[0])),
        (same(), HEAD, check(100, "Docs")),
        (same(), HEAD, cancelled),
    ] {
        assert_eq!(
            refused(runs, head, wanted).await,
            Err(ReadError::Unavailable)
        );
    }

    // A scope that is not exactly this run's, or not exactly the schema, is no scope.
    let with_scope = async |artifacts: &[Value], bytes: Vec<u8>| {
        let _http = orbit_api(same(), 1, &job, &log, artifacts, bytes);
        failures::attempt(API, &orbit(), REPOSITORY, HEAD, 42, &[check(100, names[0])])
            .await
            .unwrap()
            .scope
    };
    let own = [artifact(9, "ci-scope-v1-attempt-1", 42)];
    assert!(with_scope(&own, scope.clone()).await.is_some());
    for (field, value) in [
        ("version", json!(2)),
        ("run", json!(41)),
        ("attempt", json!(2)),
        ("head", json!(SHA)),
        ("repository", json!("someone/orbit")),
        ("workflow", json!(".github/workflows/other.yml")),
        ("unexpected", json!(true)),
    ] {
        let mut changed = scope_json(1);
        changed[field] = value;
        let bytes = packed("scope.json", &changed);
        assert_eq!(with_scope(&own, bytes).await, None, "{field}");
    }
    assert_eq!(
        with_scope(&own, packed("other.json", &scope_json(1))).await,
        None
    );
    let mut large = own.clone();
    large[0]["size_in_bytes"] = json!(1 << 30);
    let twice = [own[0].clone(), artifact(10, "ci-scope-v1-attempt-1", 42)];
    let later = [artifact(9, "ci-scope-v1-attempt-2", 42)];
    let foreign = [artifact(9, "ci-scope-v1-attempt-1", 41)];
    for artifacts in [&large[..], &twice, &later, &foreign, &[]] {
        assert_eq!(
            with_scope(artifacts, scope.clone()).await,
            None,
            "{artifacts:?}"
        );
    }
}

/// Each runner's own words give the package and test; a log that shows fewer failures than it counts is incomplete.
#[test]
fn failure_logs_name_the_package_and_test_of_every_runner() {
    let read = |log: &str| {
        let read = failure_log::read(log);
        let found: Vec<_> = read
            .found
            .iter()
            .map(|f| format!("{}|{}|{}", f.suite, f.identity, f.files.join(",")))
            .collect();
        (found, read.complete)
    };
    let one = |text: &str| (vec![text.to_owned()], true);
    // `cargo test` names the package only after the test binary.
    let libtest = "test tests::hub_hosts::hub_host_reconnects ... FAILED\n\nfailures:\n\n---- tests::hub_hosts::hub_host_reconnects stdout ----\nthread 'tests::hub_hosts::hub_host_reconnects' (81) panicked at crates/conn-panel-device/src/tests/hub_hosts.rs:201:5:\nboom\n\nfailures:\n    tests::hub_hosts::hub_host_reconnects\n\ntest result: FAILED. 9 passed; 1 failed; 0 ignored\n\nerror: test failed, to rerun pass `-p conn-panel-device --lib`\n";
    assert_eq!(
        read(libtest),
        one(
            "conn-panel-device|tests::hub_hosts::hub_host_reconnects|crates/conn-panel-device/src/tests/hub_hosts.rs"
        )
    );
    assert!(!read(&libtest.replace("1 failed", "2 failed")).1);
    assert_eq!(
        read(
            "error[E0425]: cannot find value `x`\n   --> crates/hub/src/api.rs:12:5\nwarning: unused\n  --> crates/hub/src/b.rs:1:1\nerror: could not compile `orbit-hub` (lib) due to 1 previous error; 1 warning emitted\n"
        ),
        one(
            "orbit-hub|error[E0425]: cannot find value `x` in crates/hub/src/api.rs|crates/hub/src/api.rs"
        )
    );
    assert_eq!(
        read("Diff in /home/runner/work/orbit/orbit/crates/hub/src/api.rs:7:\n"),
        one("rustfmt|unformatted crates/hub/src/api.rs|crates/hub/src/api.rs")
    );
    assert_eq!(
        read(
            "FAIL: test_a (test_surfaces.SelectorTests.test_a)\n  File \"/home/runner/work/orbit/orbit/tools/ci-plan/test_surfaces.py\", line 9, in test_a\nFAILED (failures=1)\n"
        ),
        one("unittest|test_surfaces.SelectorTests.test_a|tools/ci-plan/test_surfaces.py")
    );
    assert_eq!(
        read("proofs/offline/a.test.ts:\n(fail) engine > stops [1.20ms]\n 1 fail\n"),
        one("bun|proofs/offline/a.test.ts engine > stops|proofs/offline/a.test.ts")
    );
    // nextest repeats each failed test in libtest's words.
    let nextest = "FAIL [ 0.1s] orbit-agent::bin/orbit-agent macos::scaleset::tests::drains\ntest macos::scaleset::tests::drains ... FAILED\ntest result: FAILED. 0 passed; 1 failed;\nSummary [ 1s] 2 tests run: 1 passed, 1 failed, 0 skipped\n";
    assert_eq!(
        read(nextest),
        one("orbit-agent|orbit-agent::bin/orbit-agent macos::scaleset::tests::drains|")
    );
    // It names them again after its summary, which is all a verbose failure leaves of them in the bounded excerpt.
    let first = "FAIL [ 0.1s] orbit-hub api::nodes::list\n";
    let output = "    the fixture answered a request\n".repeat(600);
    let summary = "Summary [ 1s] 9 tests run: 8 passed (1 slow), 1 failed, 0 skipped\n";
    let log = brief_excerpt(&format!(
        "{first}{output}thread 'api::nodes::list' (7) panicked at crates/hub/src/a.rs:1:2:\nboom\n{output}{summary}{first}##[error]exit 100\n"
    ));
    assert_eq!(log.matches("FAIL [").count(), 1);
    assert!(log.find("Summary [") < log.find("FAIL ["));
    assert_eq!(
        read(&log),
        one("orbit-hub|api::nodes::list|crates/hub/src/a.rs")
    );
    // Neither a repeated name nor an unread summary stands for another failure.
    for (counted, rest) in [
        ("2 failed", "0 skipped"),
        ("1 failed, 1 timed out", "0 skipped"),
    ] {
        let short =
            format!("{first}Summary [ 1s] 5/9 tests run: 3 passed, {counted}, {rest}\n{first}");
        assert_eq!(
            read(&short),
            (vec!["orbit-hub|api::nodes::list|".into()], false)
        );
    }
    assert!(!read(first).1);
    assert_eq!(
        read("##[error]Process completed with exit code 1.\n"),
        (vec![], false)
    );
}

/// Conn for Mac's runner prints each failed target's output under its label, then a bounded recap. The fixture is that
/// script's own output, which `tools/ci-plan/test_surfaces.py` compares with it.
#[test]
fn the_gpui_runners_labels_and_recap_name_each_package_and_test() {
    let fixture = include_str!("testdata/gpui-runner.txt");
    let case = |name: &str| {
        let (_, rest) = fixture.split_once(&format!("=== {name}\n")).unwrap();
        rest.split("\n=== ").next().unwrap()
    };
    // What is left when the excerpt starts after the targets' own output.
    let recap = |name: &str| {
        let log = case(name);
        &log[log.find("==> failure recap").unwrap()..]
    };
    let read = |log: &str| {
        let read = failure_log::read(log);
        let found: Vec<_> = read
            .found
            .iter()
            .map(|f| format!("{}|{}|{}", f.suite, f.identity, f.files.join(",")))
            .collect();
        (found, read.complete)
    };
    let device = "conn-panel-device|tests::hub_hosts::hub_host_reconnects|crates/conn-panel-device/src/tests/hub_hosts.rs";
    let crash = "conn-cef-host|conn-cef-host :: live_cef (test) panic in crates/conn-cef-host/tests/live_cef.rs|crates/conn-cef-host/tests/live_cef.rs";
    for log in [case("one"), recap("one")] {
        assert_eq!(read(log), (vec![device.to_owned()], true));
    }
    for log in [case("crash"), recap("crash")] {
        assert_eq!(read(log), (vec![crash.to_owned()], true));
    }

    // The output names all 31 tests. The recap says that it left some out, so on its own it is short.
    let (found, complete) = read(case("many"));
    assert_eq!((found.len(), complete), (31, true));
    assert!(found.contains(&device.to_owned()));
    let (found, complete) = read(recap("many"));
    assert!(found.contains(&device.to_owned()) && !complete, "{found:?}");

    // Eighteen targets: the recap names the last ten only by label.
    let (found, complete) = read(case("crowd"));
    assert_eq!((found.len(), complete), (54, true));
    let (found, complete) = read(recap("crowd"));
    assert_eq!((found.len(), complete), (24, false));

    // Only Cargo's own hint names a doctest's package, and the recap does not repeat it.
    let (found, complete) = read(case("doctest"));
    assert_eq!(
        (found, complete),
        (
            vec!["conn-ui|crates/conn-ui/src/lib.rs - button|crates/conn-ui/src/lib.rs".to_owned()],
            true
        )
    );
    assert!(!read(recap("doctest")).1);

    // The excerpt left out the middle of the failed output, where one target ends and the next starts.
    let cut = case("many").replacen(
        "--- end: conn-panel-device (lib) ---",
        "... [backtrace omitted] ...",
        1,
    );
    let (found, _) = read(&cut);
    assert!(
        found
            .iter()
            .filter(|f| f.starts_with("conn-app|"))
            .all(|f| f.contains("|tests::many::")),
        "{found:?}"
    );
}

/// A job that stopped before the checkout ran no repository code, but only a named outage makes that GitHub's doing.
#[laravel::test(app = crate::app::testing)]
async fn only_a_named_outage_before_the_checkout_is_infrastructure() {
    store_app(TEST_KEY).await;
    let outage =
        "Error: Response status code does not indicate success: 503 (Service Unavailable).\n";
    let missing = "##[error]Unable to resolve action `actions/checkout@0000`, unable to find version `0000`\n";
    let setup = json!([{"name": "Set up job", "conclusion": "failure"}]);
    let tested = json!([
        {"name": "Set up job", "conclusion": "success"},
        {"name": "Test", "conclusion": "failure"},
    ]);
    for (steps, log, proven) in [
        (&setup, outage.to_owned(), true),
        (&setup, missing.to_owned(), false),
        (&setup, format!("{outage}{missing}"), false),
        (&setup, String::new(), false),
        (&tested, outage.to_owned(), false),
    ] {
        let mut job = red_job(100, 1, "Docs");
        job["steps"] = steps.clone();
        let runs = client::sequence().push(pull_run(1)).push(pull_run(1));
        let _http = orbit_api(runs, 1, &[job], &[(100, log.clone())], &[], Vec::new());
        let read = failures::attempt(API, &orbit(), REPOSITORY, HEAD, 42, &[check(100, "Docs")])
            .await
            .unwrap();
        assert_eq!(read.jobs[0].before_checkout, proven, "{log}");
    }
}

/// A rerun sends one request for the attributed job alone. Several run as every failed job of the attempt, so another
/// failed job refuses it.
#[laravel::test(app = crate::app::testing)]
async fn a_rerun_never_runs_a_job_nobody_attributed() {
    use orbit_extension::ci::{FailedJobsRerun, RerunOutcome};
    store_app(TEST_KEY).await;
    let jobs = [
        red_job(100, 1, "Docs"),
        red_job(101, 1, "lint"),
        red_job(102, 1, "slow"),
    ];
    let mut write = mint_reply();
    write["token"] = json!("ghs_rerun");
    write["permissions"]["actions"] = json!("write");
    let one = "/actions/jobs/100/rerun";
    let all = "/actions/runs/42/rerun-failed-jobs";
    for (asked, attempt, outcome, path) in [
        (vec![100], 1, RerunOutcome::Accepted, Some(one)),
        (vec![100, 101], 1, RerunOutcome::Broader, None),
        (vec![100, 101, 102], 1, RerunOutcome::Accepted, Some(all)),
        (vec![100], 2, RerunOutcome::Changed, None),
        (vec![103], 1, RerunOutcome::Changed, None),
    ] {
        crate::github::read_cache::resolve().await.unwrap().clear();
        let runs = client::sequence().push(pull_run(1));
        let mints = client::sequence().push(mint_reply()).push(write.clone());
        let http = client::fake()
            .with(MINT, mints)
            .with(
                "api.github.com/repositories/1486801149/actions/jobs/100/rerun",
                client::response().status(201),
            )
            .with(
                &format!("{ORBIT_RUNS}/42/rerun-failed-jobs"),
                client::response().status(201),
            )
            .with(
                "api.github.com/repos/hardimpactdev/orbit/installation",
                json!({"id": INSTALLATION, "app_id": 77, "app_slug": "orbit-acme"}),
            )
            .with(
                "api.github.com/repositories/1486801149",
                json!({"id": REPOSITORY, "full_name": "hardimpactdev/orbit"}),
            )
            .with(&format!("{ORBIT_RUNS}/42"), runs)
            .with(
                &format!("{ORBIT_RUNS}/42/attempts/1/jobs?*"),
                jobs_of(&jobs),
            )
            .prevent_stray_requests();
        let request = FailedJobsRerun {
            run: 42,
            attempt,
            head: orbit_proto::instance_check::Commit::parse(HEAD).unwrap(),
            jobs: asked.clone(),
            summaries: Vec::new(),
        };
        let done = failures::rerun(API, &orbit(), REPOSITORY, &request).await;
        assert_eq!(done, Ok(outcome), "{asked:?}");
        let sent: Vec<String> = http
            .sent()
            .iter()
            .filter(|request| request.url().contains("/rerun"))
            .map(|request| request.url().to_owned())
            .collect();
        assert_eq!(sent.len(), usize::from(path.is_some()), "{asked:?}");
        assert!(
            sent.iter().all(|url| url.ends_with(path.unwrap())),
            "{sent:?}"
        );
    }
}

#[test]
fn diagnostic_excerpt_extracts_bounded_redacted_tail_and_strips_ansi() {
    let mut log = String::new();
    for i in 0..60 {
        log.push_str(&format!(
            "2026-12-28T10:00:{i:02}.1234567Z step line {i}\n\n"
        ));
    }
    log.push_str("2026-12-28T10:01:01.0000000Z \x1b[31mfatal: gh token ghp_0123456789abcdefghijklmnopqrstuvwxyz0123\x1b[0m\n");
    log.push_str(
        "2026-12-28T10:01:02.0000000Z Authorization: Bearer synthetic_bearer_secret_token_98765\n",
    );
    log.push_str("2026-12-28T10:01:03.0000000Z remote: https://ci-user:supersecretpass@git.example.test/org/repo.git\n");
    log.push_str("2026-12-28T10:01:04.0000000Z custom-script: exited unexpectedly\n");

    let excerpt = failures::diagnostic_excerpt(&log).expect("non-empty excerpt");
    let lines: Vec<&str> = excerpt.lines().collect();
    assert_eq!(
        lines.len(),
        40,
        "expected last 40 non-empty lines:\n{excerpt}"
    );
    assert!(
        !excerpt.contains("step line 0"),
        "earlier lines should be dropped"
    );
    assert!(
        excerpt.contains("step line 59"),
        "recent lines should be kept"
    );
    assert!(
        !excerpt.contains("\x1b["),
        "ANSI escapes must be stripped:\n{excerpt}"
    );
    assert!(
        !excerpt.contains("2026-12-28T10:01:"),
        "timestamps should be stripped:\n{excerpt}"
    );
    assert!(
        !excerpt.contains("ghp_0123456789"),
        "ghp token leaked:\n{excerpt}"
    );
    assert!(
        !excerpt.contains("synthetic_bearer_secret_token_98765"),
        "bearer token leaked:\n{excerpt}"
    );
    assert!(
        !excerpt.contains("supersecretpass"),
        "URL credentials leaked:\n{excerpt}"
    );
    assert!(excerpt.contains(orbit_redact::REDACTED), "{excerpt}");
    assert!(
        excerpt.ends_with("custom-script: exited unexpectedly"),
        "{excerpt}"
    );

    // Multi-byte UTF-8 input past 4 KiB stays valid UTF-8 within 4096 bytes and preserves the tail.
    let long = format!("{}final-marker\n", "é".repeat(3000));
    let capped = failures::diagnostic_excerpt(&long).expect("capped excerpt");
    assert!(capped.len() <= 4096, "len={}", capped.len());
    assert!(capped.ends_with("final-marker"), "{capped}");

    // Blank / whitespace-only log returns None.
    assert_eq!(failures::diagnostic_excerpt("   \n\n\t\n"), None);
}

#[test]
fn diagnostic_excerpt_redacts_cookies_osc_escapes_and_control_split_secrets() {
    let log = concat!(
        "2026-12-28T10:00:01Z \x1b]0;ci-title\x07Cookie: session=synthetic_cookie_val; theme=dark\n",
        "2026-12-28T10:00:02Z Set-Cookie: sid=synthetic_set_cookie_val; HttpOnly\n",
        // Control characters inserted inside secrets must be stripped BEFORE credential redaction
        // so redaction never misses reconstructed tokens or headers.
        "2026-12-28T10:00:03Z ghp_\x000123456789abcdefghijklmnopqrstuvwxyz0123\n",
        "2026-12-28T10:00:04Z Coo\x00kie: sid=split_cookie_secret\n",
        "2026-12-28T10:00:05Z Authorization: Bearer \x07synthetic_split_bearer_token\n",
        "2026-12-28T10:00:06Z custom-tool: failed after request\n",
    );
    let excerpt = failures::diagnostic_excerpt(log).expect("non-empty excerpt");
    for leaked in [
        "synthetic_cookie_val",
        "synthetic_set_cookie_val",
        "ghp_0123456789",
        "split_cookie_secret",
        "synthetic_split_bearer_token",
        "ci-title",
        "\x1b]",
        "\x00",
        "\x07",
    ] {
        assert!(
            !excerpt.contains(leaked),
            "leaked {leaked:?} in:\n{excerpt}"
        );
    }
    assert!(excerpt.contains(orbit_redact::REDACTED), "{excerpt}");
    assert!(
        excerpt.ends_with("custom-tool: failed after request"),
        "{excerpt}"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn failed_attempt_attaches_redacted_excerpt_only_when_no_failure_identified() {
    store_app(TEST_KEY).await;
    let structured_complete = "2026-12-27T10:00:00.1Z \u{1b}[31m        FAIL\u{1b}[0m [   0.412s] ( 1/10) orbit-hub api::a\n\
         2026-12-27T10:00:01.1Z Summary [  2.000s] 10 tests run: 9 passed, 1 failed, 0 skipped\n\
         2026-12-27T10:00:02.2Z ##[error]Process completed with exit code 100.\n";
    let structured_partial = "2026-12-27T10:00:00.1Z \u{1b}[31m        FAIL\u{1b}[0m [   0.412s] ( 1/10) orbit-hub api::b\n\
         2026-12-27T10:00:01.1Z Summary [  2.000s] 10 tests run: 8 passed, 2 failed, 0 skipped\n\
         2026-12-27T10:00:02.2Z ##[error]Process completed with exit code 100.\n";
    let unidentified = "2026-12-27T10:00:00.1Z \x1b[31mtoken=ghp_0123456789abcdefghijklmnopqrstuvwxyz0123\x1b[0m\n\
         2026-12-27T10:00:01.1Z Authorization: Bearer synthetic_bearer_secret_token_98765\n\
         2026-12-27T10:00:02.1Z https://ci-user:supersecretpass@git.example.test/org/repo.git\n\
         2026-12-27T10:00:03.1Z custom-tool: configuration missing\n\
         2026-12-27T10:00:03.2Z ##[error]Process completed with exit code 1.\n";

    let jobs = [
        red_job(100, 1, "Rust tests (hub-1)"),
        red_job(101, 1, "Rust tests (hub-2)"),
        red_job(102, 1, "Docs"),
    ];
    let logs = [
        (100, structured_complete.to_owned()),
        (101, structured_partial.to_owned()),
        (102, unidentified.to_owned()),
    ];
    let runs = client::sequence().push(pull_run(1)).push(pull_run(1));
    let artifacts = [artifact(9, "ci-scope-v1-attempt-1", 42)];
    let _http = orbit_api(
        runs,
        1,
        &jobs,
        &logs,
        &artifacts,
        packed("scope.json", &scope_json(1)),
    );
    let checks = [
        check(100, "Rust tests (hub-1)"),
        check(101, "Rust tests (hub-2)"),
        check(102, "Docs"),
    ];
    let read = failures::attempt(API, &orbit(), REPOSITORY, HEAD, 42, &checks)
        .await
        .unwrap();

    // Complete structured failure: excerpt stays None, and JSON serialization omits `excerpt`.
    assert!(read.jobs[0].complete);
    assert_eq!(read.jobs[0].failures.len(), 1);
    assert_eq!(read.jobs[0].excerpt, None);
    let serialized_none = serde_json::to_value(&read.jobs[0]).unwrap();
    assert!(
        serialized_none.get("excerpt").is_none(),
        "{serialized_none}"
    );

    // Partial structured failure: failures were identified, so excerpt stays None.
    assert!(!read.jobs[1].complete);
    assert_eq!(read.jobs[1].failures.len(), 1);
    assert_eq!(read.jobs[1].excerpt, None);

    // Unidentified failure: excerpt contains redacted stderr tail without secrets or ANSI codes.
    assert!(!read.jobs[2].complete);
    assert!(read.jobs[2].failures.is_empty());
    let excerpt = read.jobs[2].excerpt.as_deref().expect("excerpt populated");
    assert!(
        excerpt.contains("custom-tool: configuration missing"),
        "{excerpt}"
    );
    assert!(excerpt.contains(orbit_redact::REDACTED), "{excerpt}");
    assert!(!excerpt.contains("ghp_0123456789"), "{excerpt}");
    assert!(
        !excerpt.contains("synthetic_bearer_secret_token_98765"),
        "{excerpt}"
    );
    assert!(!excerpt.contains("supersecretpass"), "{excerpt}");
    assert!(!excerpt.contains("\x1b["), "{excerpt}");

    // Serde round-trip preserves excerpt when Some and defaults to None when omitted.
    let serialized_some = serde_json::to_value(&read.jobs[2]).unwrap();
    assert_eq!(serialized_some["excerpt"].as_str(), Some(excerpt));
    let mut without_excerpt = serialized_some;
    without_excerpt.as_object_mut().unwrap().remove("excerpt");
    let decoded: orbit_extension::ci::FailedJob = serde_json::from_value(without_excerpt).unwrap();
    assert_eq!(decoded.excerpt, None);
}

/// Every failure `log` names as `suite|identity|files`, and whether those are all of them.
fn named_failures(log: &str) -> (Vec<String>, bool) {
    let read = failure_log::read(log);
    let found = read
        .found
        .iter()
        .map(|f| format!("{}|{}|{}", f.suite, f.identity, f.files.join(",")))
        .collect();
    (found, read.complete)
}

/// Pest, and Laravel's `artisan test`, head each failure with its class and test. Pest cuts the name to the terminal.
#[test]
fn pest_failures_name_each_test_and_its_files() {
    let log = "  \u{1b}[41;1m FAILED \u{1b}[49;22m \u{1b}[1mTests\\Feature\\AdminUserCommandTest\u{1b}[22m \u{1b}[90m>\u{1b}[39m it signs the operator out everywhere, and the printed password works   \n  Failed asserting that two strings are identical.\n\n  at \u{1b}[32mtests/Feature/AdminUserCommandTest.php\u{1b}[39m:\u{1b}[32m51\u{1b}[39m\n  ➜  51▕ expect($a)->toBe($b);\n\n  1   tests/Feature/AdminUserCommandTest.php:51\n\n   FAILED  Tests\\Unit\\MoneyTest > `format` → it rounds > half   RuntimeException   \n  boom\n\n  at app/Money.php:12\n      +3 vendor frames \n  4   vendor/laravel/framework/src/Run.php:9\n  5   tests/Unit/MoneyTest.php:8\n\n\n  Tests:    2 failed, 1 skipped, 40 passed (99 assertions)\n  Duration: 0.06s\n";
    let both = vec![
        "pest|Tests\\Feature\\AdminUserCommandTest > it signs the operator out everywhere, and the printed password works|tests/Feature/AdminUserCommandTest.php".to_owned(),
        "pest|Tests\\Unit\\MoneyTest > format → it rounds > half|app/Money.php,tests/Unit/MoneyTest.php".to_owned(),
    ];
    assert_eq!(named_failures(log), (both.clone(), true));
    // More counted than named, a repeated name and a missing summary all leave failures unknown.
    assert_eq!(
        named_failures(&log.replace("2 failed", "3 failed")),
        (both.clone(), false)
    );
    let (failures, _) = log.split_once("  Tests:").unwrap();
    assert_eq!(named_failures(failures), (both.clone(), false));
    assert_eq!(
        named_failures(&format!(
            "{failures}{}",
            log.replace("2 failed", "3 failed")
        )),
        (both, false)
    );
    assert_eq!(
        named_failures("  Tests:    1 failed, 2 passed (3 assertions)\n"),
        (vec![], false)
    );

    // A summary the log stops inside counts nothing.
    for summary in [
        "Tests:  2 fai",
        "Tests:",
        "Tests:    2 failed, 1 skipped, 40 passed",
        "Tests:    2 failed, 1 skipped, 40 passed (99 asser",
    ] {
        assert!(
            !named_failures(&format!("{failures}{summary}\n")).1,
            "{summary}"
        );
    }
}

/// `titles` failing in one class, as Pest prints them: a list with room for most names, then headings cut to `shown`.
fn pest_log(list: &[&str], headings: &[&str]) -> String {
    use std::fmt::Write as _;
    let mut log = String::from("   FAIL  Tests\\Feature\\AdminTest - 1 todo\n");
    for title in list {
        writeln!(log, "  ⨯ {title}").unwrap();
    }
    log.push_str("  ✓ it signs the operator out of one device only   0.02s  \n");
    for title in headings {
        writeln!(
            log,
            "   FAILED  Tests\\Feature\\AdminTest > {title}   \n  at tests/Feature/AdminTest.php:5\n"
        )
        .unwrap();
    }
    writeln!(
        log,
        "  Tests:    {} failed, 1 passed (3 assertions)",
        headings.len()
    )
    .unwrap();
    log
}

/// A heading cut to the terminal's width names a test only through the list above it.
#[test]
fn a_cut_pest_heading_needs_the_whole_name_from_the_list() {
    let named = |title: &str| {
        format!("pest|Tests\\Feature\\AdminTest > {title}|tests/Feature/AdminTest.php")
    };
    let cut = "it signs the operator out ev…";
    let whole = "it signs the operator out everywhere, and the printed password works";
    // Alone it is shown to a person and decides nothing, however much of it is left.
    assert_eq!(
        named_failures(&pest_log(&[], &[cut])),
        (vec![named(cut)], false)
    );
    for row in [format!("{whole}   0.02s  "), whole.to_owned()] {
        assert_eq!(
            named_failures(&pest_log(&[&row], &[cut])),
            (vec![named(whole)], true)
        );
    }
    assert_eq!(
        named_failures(&pest_log(
            &["a group → it does code in a nested place   0.02s"],
            &["`a group` → it does `…  RuntimeException"]
        )),
        (
            vec![named("a group → it does code in a nested place")],
            true
        )
    );
    // The list was cut too, or leaves open which of two tests a heading means.
    let other = "it signs the operator out every night";
    for (list, headings) in [
        (
            vec!["it signs the operator out everywhere, and the printed password wor… 0.03s"],
            vec![cut],
        ),
        (vec![whole, other], vec![cut]),
        (vec![whole, other], vec![cut, cut]),
        (vec![whole], vec![cut, cut]),
        (vec![whole], vec!["it signs the operator…", cut]),
    ] {
        assert!(
            !named_failures(&pest_log(&list, &headings)).1,
            "{list:?} {headings:?}"
        );
    }
    // One whose own heading is whole is not what the cut one means.
    let (found, complete) = named_failures(&pest_log(&[whole, other], &[cut, other]));
    assert_eq!((found, complete), (vec![named(other), named(whole)], true));
}

/// Numbers and long names keep tests apart, also past the bound of an identity.
#[test]
fn tests_that_differ_only_in_a_number_or_past_the_bound_stay_apart() {
    let long = "é".repeat(200);
    let pairs = [
        ("accepts 2024".to_owned(), "accepts 2025".to_owned()),
        ("loads deadbeef01".to_owned(), "loads deadbeef02".to_owned()),
        (format!("{long} a"), format!("{long} b")),
    ];
    for (a, b) in &pairs {
        let vitest = format!(
            "⎯⎯ Failed Tests 2 ⎯⎯\n FAIL  dates.test.ts > {a}\n⎯⎯[1/2]⎯\n FAIL  dates.test.ts > {b}\n⎯⎯[2/2]⎯\n Test Files  1 failed (1)\n      Tests  2 failed (2)\n   Start at  21:57:07\n"
        );
        let pest = format!(
            " FAILED  Tests\\DatesTest > {a}\n FAILED  Tests\\DatesTest > {b}\n Tests:  2 failed (2 assertions)\n"
        );
        let phpunit = format!(
            "There were 2 failures:\n\n1) Tests\\DatesTest::test_a@{a} with data (1)\n\n2) Tests\\DatesTest::test_a@{b} with data (1)\n\nFAILURES!\nTests: 2, Assertions: 2, Failures: 2.\n"
        );
        for log in [vitest, pest, phpunit] {
            let read = failure_log::read(&log);
            assert_eq!((read.found.len(), read.complete), (2, true), "{log}");
            assert!(read.found.iter().all(|f| f.identity.len() <= 240));
            assert_eq!(read, failure_log::read(&log));
            // The same name twice is one failure, not the two that the summary counts.
            let same = failure_log::read(&log.replace(b.as_str(), a));
            assert_eq!((same.found.len(), same.complete), (1, false), "{log}");
        }
    }
}

/// PHPUnit numbers its errors and failures under their own headings, and lists risky tests the same way.
#[test]
fn phpunit_failures_name_each_test_and_its_files() {
    let log = "There was 1 error:\n\n1) Tests\\Unit\\MoneyTest::test_parses\nLogicException: bad\n\n/home/runner/work/shop/shop/app/Money.php:6\n/home/runner/work/shop/shop/vendor/acme/a/Run.php:7\n/home/runner/work/shop/shop/tests/Unit/MoneyTest.php:9\n\n--\n\nThere were 2 failures:\n\n1) Tests\\Unit\\MoneyTest::test_rows@a row with data ('synthetic-value')\nFailed asserting that 1 is identical to 0.\n\n/home/runner/work/shop/shop/tests/Unit/MoneyTest.php:8\n\n2) Tests\\Unit\\MoneyTest::test_rows with data set \"b (old)\" ('synthetic-value')\nFailed asserting that 1 is identical to 0.\n\n/home/runner/work/shop/shop/tests/Unit/MoneyTest.php:8\n\n--\n\nThere was 1 risky test:\n\n1) Tests\\Unit\\MoneyTest::test_risky\nThis test did not perform any assertions\n\nERRORS!\nTests: 6, Assertions: 4, Errors: 1, Failures: 2, PHPUnit Warnings: 1, Risky: 1.\n";
    let all = vec![
        "phpunit|Tests\\Unit\\MoneyTest::test_parses|app/Money.php,tests/Unit/MoneyTest.php".to_owned(),
        "phpunit|Tests\\Unit\\MoneyTest::test_rows with data set \"b (old)\"|tests/Unit/MoneyTest.php".to_owned(),
        "phpunit|Tests\\Unit\\MoneyTest::test_rows@a row|tests/Unit/MoneyTest.php".to_owned(),
    ];
    assert_eq!(named_failures(log), (all, true));
    assert!(!named_failures(&log.replace("Failures: 2", "Failures: 3")).1);
    assert!(!named_failures(log.split_once("ERRORS!").unwrap().0).1);
    // A summary the log stops inside counts nothing.
    let (failures, _) = log.split_once("Tests: 6").unwrap();
    for summary in [
        "Tests: 6, Asser",
        "Tests: 6, Assertions: 4,",
        "Tests: 6, Assertions: 4, Errors: 1, Failures:",
        "Tests: 6, Assertions: 4, Errors: 1, Failures: 2",
    ] {
        assert!(
            !named_failures(&format!("{failures}{summary}\n")).1,
            "{summary}"
        );
    }
    // The excerpt starts inside the list: what it still shows is not all.
    let (found, complete) = named_failures(&log[log.find("There were 2").unwrap()..]);
    assert_eq!((found.len(), complete), (2, false));

    let one = "There was 1 failure:\n\n1) Tests\\Unit\\MoneyTest::test_adds\nFailed.\n\n/home/runner/work/shop/shop/tests/Unit/MoneyTest.php:5\n\nFAILURES!\nTests: 3, Assertions: 3, Failures: 1.\n";
    assert_eq!(
        named_failures(one),
        (
            vec!["phpunit|Tests\\Unit\\MoneyTest::test_adds|tests/Unit/MoneyTest.php".to_owned()],
            true
        )
    );
    // Warnings alone can fail a run, and name no failed test.
    assert_eq!(
        named_failures(
            "There was 1 risky test:\n\n1) Tests\\Unit\\MoneyTest::test_risky\n\nOK, but there were issues!\nTests: 3, Assertions: 3, Risky: 1.\n"
        ),
        (vec![], false)
    );
}

/// Vitest lists failed suites, then failed tests, with a numbered divider after each error, then counts both.
#[test]
fn vitest_failures_name_each_test_and_its_files() {
    let log = " RUN  v5.1.2 /home/runner/work/shop/shop\n\n ❯ resources/js/money.test.ts (5 tests | 3 failed) 6ms\n\n⎯⎯⎯⎯⎯⎯ Failed Suites 1 ⎯⎯⎯⎯⎯⎯⎯\n\n FAIL  resources/js/broken.test.ts [ resources/js/broken.test.ts ]\nReferenceError: it is not defined\n ❯ resources/js/setup.ts:2:1\n\n⎯⎯⎯⎯⎯⎯[1/4]⎯\n\n⎯⎯⎯⎯⎯⎯⎯ Failed Tests 3 ⎯⎯⎯⎯⎯⎯⎯\n\n FAIL  resources/js/money.test.ts > money > rounds > half\n FAIL  resources/js/money.test.ts > money > adds\nAssertionError: expected 1 to be 2 // Object.is equality\n ❯ check resources/js/money.ts:9:28\n ❯ run node_modules/vitest/dist/index.js:4:1\n ❯ listOnTimeout node:internal/timers:685:17\n\n⎯⎯⎯⎯⎯⎯[2/4]⎯\n\n FAIL  |unit| resources/js/flaky.test.ts > loads (initial run)\nError: one\n\n⎯⎯⎯⎯⎯⎯[3/4]⎯\n\n FAIL  |unit| resources/js/flaky.test.ts > loads (1st retry)\nError: two\n\n⎯⎯⎯⎯⎯⎯[4/4]⎯\n\n\n Test Files  3 failed | 1 passed (4)\n      Tests  3 failed | 2 passed (5)\n   Start at  21:57:07\n";
    let all = vec![
        "vitest|resources/js/broken.test.ts|resources/js/broken.test.ts,resources/js/setup.ts".to_owned(),
        "vitest|resources/js/money.test.ts > money > adds|resources/js/money.test.ts,resources/js/money.ts".to_owned(),
        "vitest|resources/js/money.test.ts > money > rounds > half|resources/js/money.test.ts,resources/js/money.ts".to_owned(),
        "vitest||unit| resources/js/flaky.test.ts > loads|resources/js/flaky.test.ts".to_owned(),
    ];
    assert_eq!(named_failures(log), (all, true));
    // Fewer named than counted, errors outside every test, no summary, and a list whose start or middle is gone.
    let (head, rest) = log.split_once("⎯⎯⎯⎯⎯⎯[1/4]⎯\n").unwrap();
    for short in [
        log.replace("3 failed | 2 passed", "4 failed | 2 passed"),
        log.replace("3 failed | 1 passed", "4 failed | 1 passed"),
        log.replace("   Start at", "     Errors  1 error\n   Start at"),
        log.split_once(" Test Files").unwrap().0.to_owned(),
        log.split_once("      Tests").unwrap().0.to_owned(),
        log.split_once(" | 2 passed").unwrap().0.to_owned(),
        log.split_once("   Start at").unwrap().0.to_owned(),
        log.replace(" | 1 passed (4)", ""),
        log.replace("Failed Suites 1", "Failed Suites 2"),
        rest.to_owned(),
        format!(
            "{head}... [backtrace omitted] ...\n{}",
            &log[log.find(" FAIL  |unit|").unwrap()..]
        ),
    ] {
        assert!(!named_failures(&short).1, "{short}");
    }

    // A file that does not load has no test to count, and a failed hook skips its tests.
    for (name, identity, tests) in [
        ("a.test.ts [ a.test.ts ]", "a.test.ts", "no tests"),
        ("a.test.ts > hooked", "a.test.ts > hooked", "1 skipped (1)"),
    ] {
        let suite = format!(
            "⎯⎯ Failed Suites 1 ⎯⎯\n\n FAIL  {name}\nError: x\n\n⎯⎯[1/1]⎯\n\n Test Files  1 failed (1)\n      Tests  {tests}\n   Start at  22:19:29\n"
        );
        assert_eq!(
            named_failures(&suite),
            (vec![format!("vitest|{identity}|a.test.ts")], true)
        );
        let (cut, _) = suite.split_once("      Tests").unwrap();
        assert!(!named_failures(cut).1, "{cut}");
    }
}

/// Vitest adds the attempts of a test that ran again to its name. A title may say something similar.
#[test]
fn only_the_attempts_vitest_adds_are_taken_off_a_name() {
    let one = |test: &str| {
        let (found, complete) = named_failures(&format!(
            "⎯⎯ Failed Tests 1 ⎯⎯\n FAIL  a.test.ts > {test}\n⎯⎯[1/1]⎯\n Test Files  1 failed (1)\n      Tests  1 failed (1)\n   Start at  21:57:07\n"
        ));
        assert!(complete && found.len() == 1, "{found:?}");
        found[0].split('|').nth(1).unwrap().to_owned()
    };
    for attempts in [
        "initial run",
        "1st retry",
        "2nd repeat",
        "11th retry",
        "3rd retry of 1st repeat",
        "initial run, 1st retry",
        "2 times in 22nd retry",
    ] {
        assert_eq!(one(&format!("saves ({attempts})")), "a.test.ts > saves");
    }
    for title in [
        "saves (with retry)",
        "saves (without retry)",
        "saves (no repeat)",
        "saves (3 times)",
        "saves (1th retry)",
        "saves (0th retry)",
        "saves (11st retry)",
        "saves (retry)",
        "saves (1 times in 1st retry)",
        "saves (many times in initial run)",
        "saves (initial run, then more)",
    ] {
        assert_eq!(one(title), format!("a.test.ts > {title}"));
    }
}

/// A cut Pest heading of another run may be another test, so the history neither matches it nor counts as read.
#[laravel::test(app = crate::app::testing)]
async fn a_cut_pest_heading_never_matches_another_run() {
    use orbit_extension::ci::FailureHistoryQuery;
    store_app(TEST_KEY).await;
    let cut = "it signs the operator out ev…";
    let (mine, theirs) = (
        "it signs the operator out everywhere, and the printed password works",
        "it signs the operator out every night",
    );
    // Each distinct log belongs to its own immutable run and job.
    for (run_id, (own, other, complete, matched)) in (50_i64..).zip([
        (pest_log(&[], &[cut]), pest_log(&[], &[cut]), false, false),
        (
            pest_log(&[mine], &[cut]),
            pest_log(&[], &[cut]),
            false,
            false,
        ),
        (
            pest_log(&[mine], &[cut]),
            pest_log(&[theirs], &[cut]),
            true,
            false,
        ),
        (
            pest_log(&[mine], &[cut]),
            pest_log(&[], &[mine]),
            true,
            true,
        ),
    ]) {
        crate::github::read_cache::resolve().await.unwrap().clear();
        let mut pushed = run(run_id, 1, "completed", json!("failure"));
        pushed["event"] = json!("push");
        pushed["pull_requests"] = json!([]);
        pushed["created_at"] = json!(Utc::now());
        let job_id = run_id * 10;
        let mut red = red_job(job_id, 1, "Tests");
        red["run_id"] = json!(run_id);
        red["head_sha"] = json!(SHA);
        let runs = client::sequence().push(pull_run(1)).push(pull_run(1));
        let _http = orbit_api(
            runs,
            1,
            &[red_job(100, 1, "Tests")],
            &[(100, own), (job_id, other)],
            &[],
            Vec::new(),
        )
        .with(
            &format!("{ORBIT_RUNS}/{run_id}/attempts/1/jobs?*"),
            jobs_of(&[red]),
        )
        .with(
            &format!("{ORBIT_RUNS}?*"),
            json!({"total_count": 1, "workflow_runs": [pushed]}),
        );
        let read = failures::attempt(API, &orbit(), REPOSITORY, HEAD, 42, &[check(100, "Tests")])
            .await
            .unwrap();
        let query = FailureHistoryQuery {
            run: 42,
            workflow: 7,
            base_branch: "main".into(),
            pull_request: 61,
            head_branch: "task-61".into(),
            head: serde_json::from_value(json!(HEAD)).unwrap(),
            signatures: read.jobs[0]
                .failures
                .iter()
                .map(|failure| failure.signature.clone())
                .collect(),
            since: Utc::now() - TimeDelta::hours(24),
        };
        let history = failures::history(API, &orbit(), REPOSITORY, &query)
            .await
            .unwrap();
        assert_eq!(
            (history.complete, !history.peers.is_empty()),
            (complete, matched)
        );
    }
}

/// An error in Vite's configuration or a plugin stops the run before any test, so it is the job's only failure.
#[test]
fn vite_startup_errors_name_the_error_and_the_configuration() {
    let hmr = "Error: You should not run the Vite HMR server in CI environments. You should build your assets for production instead.";
    let stack = "    at ensureCommandShouldRunInEnvironment (file:///home/runner/work/shop/shop/node_modules/laravel-vite-plugin/dist/index.js:1468:11)\n";
    for (log, suite) in [
        (
            format!("⎯⎯⎯⎯⎯⎯⎯ Startup Error ⎯⎯⎯⎯⎯⎯⎯⎯\n{hmr}\n{stack}"),
            "vitest",
        ),
        (
            format!("error when starting dev server:\n  Plugin: laravel\n  {hmr}\n{stack}"),
            "vite",
        ),
        (format!("{hmr}\n{stack}"), "vite"),
    ] {
        assert_eq!(
            named_failures(&log),
            (vec![format!("{suite}|{hmr}|")], true)
        );
    }
    // Vite runs a bundled copy of the configuration, whose name changes with every run.
    let config = "failed to load config from /home/runner/work/shop/shop/vite.config.ts\n\n⎯⎯⎯⎯⎯⎯⎯ Startup Error ⎯⎯⎯⎯⎯⎯⎯⎯\nTypeError: plugin is not a function\n    at file:///home/runner/work/shop/shop/node_modules/.vite-temp/vite.config.ts.timestamp-1798581428911-8faeb85c599ad8.mjs:2:7\n";
    let named = vec!["vitest|TypeError: plugin is not a function|vite.config.ts".to_owned()];
    assert_eq!(named_failures(config), (named.clone(), true));
    let (_, stack_only) = config.split_once('\n').unwrap();
    assert_eq!(named_failures(stack_only), (named, true));

    // Neither a heading, a bundler's count nor an exit code says what failed.
    for log in [
        "⎯⎯⎯⎯⎯⎯⎯ Startup Error ⎯⎯⎯⎯⎯⎯⎯⎯\n",
        "error during build:\nError: Build failed with 2 errors:\n",
        "npm error code 1\n##[error]Process completed with exit code 1.\n",
    ] {
        assert_eq!(named_failures(log), (vec![], false), "{log}");
    }
    // A failed test that prints the error is still that test's failure.
    let test = format!(
        " FAIL  resources/js/a.test.ts > starts\n{hmr}\n⎯⎯⎯[1/1]⎯\n Test Files  1 failed (1)\n      Tests  1 failed (1)\n   Start at  21:57:07\n"
    );
    assert_eq!(
        named_failures(&test),
        (
            vec!["vitest|resources/js/a.test.ts > starts|resources/js/a.test.ts".to_owned()],
            true
        )
    );
}

/// What the log prints goes into an identity only redacted and bounded.
#[test]
fn php_and_vite_identities_stay_bounded_and_hold_no_credential() {
    // The color would hide the credential from a redactor that reads the raw log.
    let secret = format!("ghp_{}", "a1B2".repeat(9));
    let (start, end) = secret.split_at(12);
    let log = format!("⎯⎯⎯ Startup Error ⎯⎯⎯\nError: refused {start}\u{1b}[31m{end}\u{1b}[39m\n");
    let (found, complete) = named_failures(&log);
    assert!(complete && found.len() == 1, "{found:?}");
    assert!(
        !found[0].contains(end) && !found[0].contains(start),
        "{found:?}"
    );

    let failed: String = (0..70)
        .map(|n| format!(" FAILED  Tests\\ATest > it {n} {}\n", "é".repeat(300)))
        .collect();
    let read = failure_log::read(&format!("{failed} Tests:  70 failed (70 assertions)\n"));
    assert_eq!((read.found.len(), read.complete), (64, false));
    assert!(read.found.iter().all(|f| f.identity.len() <= 240));
}
