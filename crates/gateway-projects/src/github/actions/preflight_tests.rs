//! The Actions preflight on synthetic GitHub answers: the identity refusal, the delivery's owner, failed reads and the
//! report's sanitized text.

use chrono::{TimeDelta, Utc};
use laravel::http::client::{self, Request};
use serde_json::{Value, json};

use super::*;
use crate::github::tests::TEST_KEY;
use crate::github::webhooks::{self, DeliveryDetail};
use orbit_gateway_test_support::github::store_app;

const API: &str = crate::github::DEFAULT_API;
const REPOSITORY: i64 = 1_486_801_149;
const INSTALLATION: i64 = 164_772_419;
const TOKEN: &str = "ghs_preflight_secret";
const SIGNATURE: &str = "sha256=0badc0ffee0badc0ffee";
const BODY_SECRET: &str = "payload-body-never-printed";

fn expected() -> Expected {
    Expected::parse(&[
        "--installation".into(),
        INSTALLATION.to_string(),
        "--repository".into(),
        REPOSITORY.to_string(),
        "--name".into(),
        "hardimpactdev/orbit".into(),
    ])
    .unwrap()
}

/// The App the test key signs for; `store_app` stores this ID.
async fn app_id() -> i64 {
    crate::github::Credentials::stored().await.unwrap().app_id
}

fn installation(id: i64, app_id: i64) -> Value {
    json!({
        "id": id,
        "app_id": app_id,
        "account": {"login": "hardimpactdev", "type": "Organization"},
        "repository_selection": "selected",
        "suspended_at": null,
        "permissions": {"actions": "read", "checks": "write", "metadata": "read", "x-odd": "read"},
    })
}

fn mint() -> Value {
    json!({
        "token": TOKEN,
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": {"actions": "read", "metadata": "read"},
        "repository_selection": "selected",
        "repositories": [{"id": REPOSITORY}],
    })
}

fn repository(id: i64, name: &str) -> Value {
    json!({"id": id, "full_name": name, "private": true})
}

fn runs() -> Value {
    json!({"total_count": 1, "workflow_runs": [{
        "id": 42,
        "run_attempt": 2,
        "repository": {"id": REPOSITORY},
        "workflow_id": 7,
        "name": "CI",
        "head_sha": "0123456789abcdef0123456789abcdef01234567",
        "head_branch": "main",
        "event": "pull_request",
        "status": "in_progress",
        "conclusion": null,
        "pull_requests": [],
        "created_at": "2026-12-16T10:00:00Z",
        "updated_at": "2026-12-16T10:05:00Z",
        "run_started_at": "2026-12-16T10:00:05Z",
    }]})
}

fn jobs() -> Value {
    let job = |id: i64, status: &str| {
        json!({
            "id": id, "run_id": 42, "run_attempt": 2, "name": "build", "workflow_name": "CI",
            "head_sha": "0123456789abcdef0123456789abcdef01234567", "labels": ["ubuntu-latest"],
            "status": status, "conclusion": null, "runner_id": null, "runner_name": null,
            "created_at": "2026-12-16T10:00:10Z", "started_at": null, "completed_at": null,
            "steps": [{"name": "log line never printed"}],
        })
    };
    json!({"total_count": 2, "jobs": [job(1, "queued"), job(2, "in_progress")]})
}

fn listing_row(id: u64, installation: i64, repository: i64) -> Value {
    json!({
        "id": id, "guid": format!("guid-{id}"), "delivered_at": "2026-12-16T09:00:00Z",
        "redelivery": false, "duration": 0.2, "status": "OK", "status_code": 200, "event": "check_run",
        "action": "completed", "installation_id": installation, "repository_id": repository,
    })
}

fn detail(id: u64, installation: i64, repository: i64) -> Value {
    let mut row = listing_row(id, installation, repository);
    row["request"] = json!({
        "headers": {"X-Hub-Signature-256": SIGNATURE, "Authorization": format!("token {TOKEN}")},
        "payload": {"secret": BODY_SECRET},
    });
    row["response"] = json!({"headers": {}, "payload": BODY_SECRET});
    row
}

/// A fake GitHub that answers every read the preflight makes, with rate-limit headers on the token's answers.
fn github(app_id: i64, installation_id: i64, repo: Value, delivery: Value) -> client::HttpFake {
    let limited = |body: Value| {
        client::response()
            .json(body)
            .header("x-ratelimit-limit", "5000")
            .header("x-ratelimit-remaining", "4990")
            .header("x-ratelimit-used", "10")
            .header("x-ratelimit-reset", "1797000000")
    };
    client::fake()
        .with(
            "api.github.com/app/installations/164772419",
            installation(installation_id, app_id),
        )
        .with(
            "api.github.com/app/installations/164772419/access_tokens",
            mint(),
        )
        .with("api.github.com/repositories/1486801149", limited(repo))
        .with(
            "api.github.com/repositories/1486801149/actions/runs?*",
            limited(runs()),
        )
        .with(
            "api.github.com/repositories/1486801149/actions/runs/42/attempts/2/jobs?*",
            limited(jobs()),
        )
        .with(
            "api.github.com/app/hook/deliveries?*",
            json!([
                listing_row(9, 1, 2),
                listing_row(7, INSTALLATION, REPOSITORY)
            ]),
        )
        .with("api.github.com/app/hook/deliveries/7", delivery)
        .prevent_stray_requests()
}

fn outcome(report: &Report, check: Check) -> &Outcome {
    &report
        .verdicts
        .iter()
        .find(|(c, _)| *c == check)
        .expect("a verdict")
        .1
}

fn assert_no_secret(text: &str) {
    for secret in [
        TOKEN,
        SIGNATURE,
        BODY_SECRET,
        "log line never printed",
        "Bearer",
        "eyJ",
    ] {
        assert!(!text.contains(secret), "{secret:?} in {text}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn the_preflight_passes_on_the_expected_source_and_prints_only_sanitized_facts() {
    store_app(TEST_KEY).await;
    let app = app_id().await;
    let http = github(
        app,
        INSTALLATION,
        repository(REPOSITORY, "hardimpactdev/orbit"),
        detail(7, INSTALLATION, REPOSITORY),
    );
    let report = run(API, &expected()).await;
    let text = report.render();
    assert!(report.passed(), "{text}");
    assert!(text.contains("permissions=actions:read,checks:write,metadata:read"));
    assert!(text.contains("runs=1 window_hours=24"));
    assert!(text.contains("run=42 attempt=2 run_status=in_progress jobs=2 in_progress=1 queued=1"));
    assert!(text.contains(
        "delivery=7 guid=guid-7 event=check_run status=OK delivered_at=2026-12-16T09:00:00Z"
    ));
    assert!(text.contains("limit=5000 remaining=4990 used=10 reset=1797000000"));
    assert!(text.ends_with("result     pass\n"));
    assert_no_secret(&text);
    // Read-only: every request is a GET, except the token request.
    for request in http.sent() {
        let r: &Request = &request;
        assert!(
            *r.method() == Method::GET || r.url().ends_with("/access_tokens"),
            "{} {}",
            r.method(),
            r.url()
        );
    }
}

#[laravel::test(app = crate::app::testing)]
async fn preflight_refuses_on_repository_or_installation_mismatch() {
    store_app(TEST_KEY).await;
    let app = app_id().await;
    let cases = [
        // GitHub answers for another installation.
        (999, repository(REPOSITORY, "hardimpactdev/orbit")),
        // The repository ID names another repository.
        (INSTALLATION, repository(REPOSITORY, "someone/else")),
    ];
    for (installation_id, repo) in cases {
        let http = github(
            app,
            installation_id,
            repo,
            detail(7, INSTALLATION, REPOSITORY),
        );
        let report = run(API, &expected()).await;
        assert!(!report.passed());
        assert!(matches!(
            outcome(&report, Check::Identity),
            Outcome::Fail(_)
        ));
        for check in [Check::Runs, Check::Jobs, Check::Delivery] {
            assert_eq!(outcome(&report, check), &Outcome::Skipped);
        }
        assert!(report.render().ends_with("result     refused\n"));
        http.assert_not_sent(|r| r.url().contains("/actions/runs") || r.url().contains("/hook/"));
    }
}

#[laravel::test(app = crate::app::testing)]
async fn a_delivery_belonging_to_another_repository_or_installation_is_rejected() {
    store_app(TEST_KEY).await;
    let app = app_id().await;
    for (installation_id, repository_id) in [(INSTALLATION, 2), (1, REPOSITORY), (1, 2)] {
        let _http = github(
            app,
            INSTALLATION,
            repository(REPOSITORY, "hardimpactdev/orbit"),
            detail(7, installation_id, repository_id),
        );
        let report = run(API, &expected()).await;
        assert!(!report.passed());
        assert_eq!(
            outcome(&report, Check::Delivery),
            &Outcome::Fail("the delivery belongs to another repository or installation".into())
        );
    }
    // A listing with no delivery for the source never reads another source's detail.
    let source = Source {
        installation_id: INSTALLATION,
        repository_id: REPOSITORY,
    };
    let http = client::fake()
        .with(
            "api.github.com/app/hook/deliveries?*",
            json!([listing_row(9, 1, 2)]),
        )
        .prevent_stray_requests();
    assert!(delivery(API, source).await.is_err());
    http.assert_not_sent(|r| r.url().contains("/hook/deliveries/9"));
}

#[laravel::test(app = crate::app::testing)]
async fn a_failed_read_yields_a_failing_verdict_not_a_pass() {
    store_app(TEST_KEY).await;
    let app = app_id().await;
    let _http = client::fake()
        .with(
            "api.github.com/app/installations/164772419",
            installation(INSTALLATION, app),
        )
        .with(
            "api.github.com/app/installations/164772419/access_tokens",
            mint(),
        )
        .with(
            "api.github.com/repositories/1486801149",
            repository(REPOSITORY, "hardimpactdev/orbit"),
        )
        .with("api.github.com/repositories/1486801149/actions/runs?*", 503)
        .with("api.github.com/app/hook/deliveries?*", 401)
        .prevent_stray_requests();
    let report = run(API, &expected()).await;
    assert!(matches!(
        outcome(&report, Check::Identity),
        Outcome::Pass(_)
    ));
    for check in [Check::Runs, Check::Jobs, Check::Delivery] {
        assert!(
            matches!(outcome(&report, check), Outcome::Fail(_)),
            "{check:?}"
        );
    }
    assert!(!report.passed());
    let text = report.render();
    assert!(text.ends_with("result     fail\n"));
    for check in ["runs", "jobs", "delivery"] {
        assert!(text.contains(&format!("\n{check:<10} fail ")), "{text}");
    }
}

#[laravel::test(app = crate::app::testing)]
async fn delivery_detail_decoding_keeps_only_the_allowlisted_fields() {
    store_app(TEST_KEY).await;
    let credentials = crate::github::Credentials::stored().await.unwrap();
    let _http = client::fake()
        .with(
            "api.github.com/app/hook/deliveries/7",
            detail(7, INSTALLATION, REPOSITORY),
        )
        .prevent_stray_requests();
    let read = webhooks::hook_delivery(API, &credentials, 7).await.unwrap();
    assert_eq!(
        read,
        DeliveryDetail {
            id: 7,
            guid: "guid-7".into(),
            event: "check_run".into(),
            delivered_at: "2026-12-16T09:00:00Z".parse().unwrap(),
            status: "OK".into(),
            installation_id: Some(INSTALLATION),
            repository_id: Some(REPOSITORY),
        }
    );
    assert_no_secret(&format!("{read:?}"));
}

#[test]
fn output_contains_no_token_or_body_material() {
    let source = Source {
        installation_id: INSTALLATION,
        repository_id: REPOSITORY,
    };
    let mut hostile: DeliveryDetail =
        serde_json::from_value(detail(7, INSTALLATION, REPOSITORY)).unwrap();
    hostile.guid = format!("{TOKEN}\n{BODY_SECRET}");
    hostile.event = SIGNATURE.into();
    hostile.status = "x".repeat(65);
    let line = accept_delivery(&hostile, source, &hostile.guid.clone()).unwrap();
    assert_eq!(
        line,
        "delivery=7 guid=withheld event=withheld status=withheld delivered_at=2026-12-16T09:00:00Z"
    );
    assert_no_secret(&line);

    let report = Report {
        verdicts: vec![
            (Check::Identity, Outcome::Pass("installation=1".into())),
            (Check::Delivery, Outcome::Pass(line)),
        ],
        budget: None,
    };
    assert_no_secret(&report.render());
    let names = permissions(&json!({"actions": "read", "Bad Name": "read", "checks": TOKEN}));
    assert_eq!(
        names.into_iter().collect::<Vec<_>>(),
        vec![("actions".into(), "read".into())]
    );
}

#[test]
fn the_expected_source_takes_each_argument_once() {
    let parsed = expected();
    assert_eq!(parsed.source.installation_id, INSTALLATION);
    assert_eq!(parsed.source.repository_id, REPOSITORY);
    for bad in [
        vec![],
        vec!["--installation", "1", "--repository", "2"],
        vec![
            "--installation",
            "1",
            "--installation",
            "1",
            "--repository",
            "2",
            "--name",
            "a/b",
        ],
        vec!["--installation", "x", "--repository", "2", "--name", "a/b"],
        vec![
            "--installation",
            "1",
            "--repository",
            "2",
            "--name",
            "a/b/c",
        ],
        vec![
            "--installation",
            "1",
            "--repository",
            "2",
            "--name",
            "a/b",
            "--token",
            "t",
        ],
    ] {
        let args: Vec<String> = bad.into_iter().map(str::to_owned).collect();
        assert_eq!(Expected::parse(&args), Err(USAGE));
    }
}
