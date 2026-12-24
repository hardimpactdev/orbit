//! Webhook hints for Actions observation, through the signed webhook route, against recorded GitHub answers. The
//! observer's worker does not run here: each test drives its passes and reads its waiting refresh, on a fixed clock.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::Application;
use laravel::http::client::{self, FakeHandler, HttpFake, Request};
use orbit_gateway_core::state::{GitHubWebhookEvent, GitHubWebhookSignal};
use serde_json::{Value, json};

use super::super::tests::{WEBHOOK_SECRET, deliver_with_guid, signature};
use crate::api::ApiResult;
use crate::api::tests::{TestState, call, state};
use crate::app::OBSERVER_NOW;
use crate::db::actions as store;
use crate::db::github as gdb;
use crate::github::actions::observe::{ActionsObserver, ORBIT};
use orbit_gateway_test_support::github::{TEST_KEY, store_app_with_secret};

const REPOSITORY: i64 = ORBIT.repository_id;
const HEAD: &str = "1111111111111111111111111111111111111111";
const OTHER_HEAD: &str = "2222222222222222222222222222222222222222";
const RUN: i64 = 501;

/// The deploy reactions the webhook sent, per repository, so parallel tests never share an entry.
static DEPLOY_SIGNALS: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());

type Reaction = Pin<Box<dyn Future<Output = ApiResult<bool>> + Send>>;

fn record_deploy(signal: GitHubWebhookSignal) -> Reaction {
    let event = match signal.event {
        GitHubWebhookEvent::Push { branch, sha } => format!("push {branch} {sha}"),
        GitHubWebhookEvent::CheckSuite {
            sha, conclusion, ..
        } => {
            format!("check_suite {sha} {conclusion}")
        }
        GitHubWebhookEvent::CheckRun {
            name,
            sha,
            conclusion,
            ..
        } => format!("check_run {name} {sha} {conclusion}"),
        _ => "other".into(),
    };
    DEPLOY_SIGNALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(signal.repository)
        .or_default()
        .push(event);
    Box::pin(async { Ok(true) })
}

fn deploy_signals(repository: &str) -> Vec<String> {
    DEPLOY_SIGNALS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(repository)
        .cloned()
        .unwrap_or_default()
}

fn testing() -> Application {
    crate::app::testing_with(|state| state.hooks.github_webhook = Some(record_deploy))
}

fn testing_without_observer() -> Application {
    crate::app::testing_without_observer(|state| {
        state.hooks.github_webhook = Some(record_deploy);
    })
}

fn check_run(repository: &str, head: &str) -> String {
    json!({
        "action": "completed",
        "repository": {"id": REPOSITORY, "full_name": repository},
        "check_run": {"name": "CI", "head_sha": head, "conclusion": "failure",
            "check_suite": {"head_branch": "main"}},
    })
    .to_string()
}

fn check_suite(repository: &str, head: &str) -> String {
    json!({
        "action": "requested",
        "repository": {"id": REPOSITORY, "full_name": repository},
        "check_suite": {"head_sha": head, "head_branch": "main"},
    })
    .to_string()
}

fn push(repository: &str, head: &str) -> String {
    json!({
        "ref": "refs/heads/main",
        "after": head,
        "deleted": false,
        "repository": {"id": REPOSITORY, "full_name": repository},
    })
    .to_string()
}

/// A signed delivery under `guid`.
async fn signed(s: &TestState, event: &str, body: &str, guid: &str) -> (StatusCode, Value) {
    deliver_with_guid(s, event, body, Some(signature(body.as_bytes())), Some(guid)).await
}

async fn observer() -> Arc<ActionsObserver> {
    laravel::container::resolve::<ActionsObserver>()
        .await
        .unwrap()
        .into()
}

/// Hint asked only for `head`, and the worker woken for it once.
async fn assert_one_hint(observer: &ActionsObserver, head: &str) {
    assert_eq!(
        observer.waiting(REPOSITORY),
        Some((false, vec![head.to_owned()]))
    );
    assert!(observer.signalled().await, "the worker is woken");
    assert!(!observer.signalled().await, "once");
}

async fn assert_no_hint(observer: &ActionsObserver) {
    assert_eq!(observer.waiting(REPOSITORY), None);
    assert!(!observer.signalled().await);
}

fn mint_reply() -> Value {
    json!({
        "token": "ghs_observer_token",
        "expires_at": (Utc::now() + TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": {"actions": "read", "metadata": "read"},
        "repository_selection": "selected",
        "repositories": [{"id": REPOSITORY, "full_name": "hardimpactdev/orbit"}],
    })
}

/// GitHub's answers for one queued run with one queued job on the head asked for.
fn answer(url: &str) -> FakeHandler {
    let rest = url.split_once("api.github.com").map_or(url, |(_, r)| r);
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    if path == "/app/installations/164772419/access_tokens" {
        return mint_reply().into();
    }
    let head = query
        .split('&')
        .find_map(|p| p.strip_prefix("head_sha="))
        .unwrap_or(HEAD);
    match path {
        "/repositories/1486801149/actions/runs" => json!({
            "total_count": 1,
            "workflow_runs": [{
                "id": RUN, "run_attempt": 1, "repository": {"id": REPOSITORY}, "workflow_id": 7,
                "name": "CI", "head_sha": head, "head_branch": "main", "event": "push",
                "status": "queued", "conclusion": null, "pull_requests": [],
                "created_at": "2026-12-16T10:00:00Z", "updated_at": "2026-12-16T10:00:05Z",
                "run_started_at": "2026-12-16T10:00:00Z",
            }],
        })
        .into(),
        "/repositories/1486801149/actions/runs/501/attempts/1/jobs" => json!({
            "total_count": 1,
            "jobs": [{
                "id": 5010, "run_id": RUN, "run_attempt": 1, "name": "test", "workflow_name": "CI",
                "head_sha": HEAD, "labels": ["self-hosted", "linux"], "status": "queued",
                "conclusion": null, "runner_id": 0, "runner_name": "",
                "created_at": "2026-12-16T10:00:10Z", "started_at": null, "completed_at": null,
            }],
        })
        .into(),
        _ => 418.into(),
    }
}

/// A fake GitHub that answers as [`answer`] and calls `during` on each request first.
fn github(during: impl Fn(&str) + Send + Sync + 'static) -> HttpFake {
    client::fake()
        .with("api.github.com/*", move |request: &Request| {
            during(request.url());
            answer(request.url())
        })
        .prevent_stray_requests()
}

/// The requests sent, as `METHOD path?query` without the base.
fn sent(http: &HttpFake) -> Vec<String> {
    http.sent()
        .iter()
        .map(|r| {
            let url = r.url();
            let rest = url.split_once("api.github.com").map_or(url, |(_, r)| r);
            format!("{} {rest}", r.method())
        })
        .collect()
}

fn head_reads(sent: &[String]) -> Vec<String> {
    sent.iter()
        .filter_map(|r| {
            r.split_once("head_sha=")
                .map(|(_, rest)| rest[..40].to_owned())
        })
        .collect()
}

async fn serve(s: &TestState, observer: &ActionsObserver) {
    assert_eq!(observer.serve_requests(&s.github_api).await, None);
}

/// The webhook's reply: `202 scheduled` for every delivery the deploy recorder accepts.
fn assert_scheduled(event: &str, (status, body): &(StatusCode, Value)) {
    assert_eq!(*status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body,
        &json!({"data": {"event": event, "handled": "scheduled"}})
    );
}

#[laravel::test(app = testing)]
async fn check_run_check_suite_and_push_each_hint_their_head(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = github(|_| {});
    let observer = observer().await;
    const THIRD_HEAD: &str = "3333333333333333333333333333333333333333";
    let heads = [
        ("check_run", check_run("acme/each", HEAD), HEAD),
        (
            "check_suite",
            check_suite("acme/each", OTHER_HEAD),
            OTHER_HEAD,
        ),
        ("push", push("acme/each", THIRD_HEAD), THIRD_HEAD),
    ];
    for (n, (event, body, head)) in heads.iter().enumerate() {
        let reply = signed(&s, event, body, &format!("guid-each-{n}")).await;
        // check_suite `requested` is not a deploy signal: that delivery stays ignored, as before.
        if *event == "check_suite" {
            assert_eq!(reply.0, StatusCode::ACCEPTED);
            assert_eq!(reply.1["data"]["handled"], "ignored");
        } else {
            assert_scheduled(event, &reply);
        }
        assert!(gdb::has_delivery(&format!("guid-each-{n}")).await.unwrap());
        assert_one_hint(&observer, head).await;

        let before = sent(&http).len();
        serve(&s, &observer).await;
        let pass = sent(&http)[before..].to_vec();
        assert_eq!(head_reads(&pass), vec![(*head).to_owned()], "{pass:?}");
        assert!(
            pass.iter()
                .all(|r| r.contains("/repositories/1486801149/") || r.contains("access_tokens")),
            "{pass:?}"
        );
        assert_no_hint(&observer).await;
    }
    assert_eq!(
        deploy_signals("acme/each"),
        vec![
            format!("check_run CI {HEAD} failure"),
            format!("push main {THIRD_HEAD}"),
        ]
    );
}

#[laravel::test(app = testing)]
async fn a_burst_of_hints_for_one_head_coalesces_into_one_refresh(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = github(|_| {});
    let observer = observer().await;
    let burst = [
        ("push", push("acme/burst", HEAD)),
        ("check_suite", check_suite("acme/burst", HEAD)),
        ("check_run", check_run("acme/burst", HEAD)),
        ("check_run", check_run("acme/burst", HEAD)),
    ];
    for (n, (event, body)) in burst.iter().enumerate() {
        let (status, _) = signed(&s, event, body, &format!("guid-burst-{n}")).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    }
    assert_one_hint(&observer, HEAD).await;
    serve(&s, &observer).await;
    assert_eq!(head_reads(&sent(&http)), vec![HEAD.to_owned()]);
    // Nothing is left for another pass.
    let done = sent(&http).len();
    serve(&s, &observer).await;
    assert_eq!(sent(&http).len(), done);
    assert_no_hint(&observer).await;
}

#[laravel::test(app = testing)]
async fn a_hint_during_a_running_pass_yields_one_follow_up(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let observer = observer().await;
    let asking = Arc::clone(&observer);
    let asked = AtomicBool::new(false);
    // Three deliveries for the head arrive while the pass reads it.
    let http = github(move |url| {
        if url.contains("head_sha=") && !asked.swap(true, Ordering::SeqCst) {
            for _ in 0..3 {
                super::hint(
                    &asking,
                    "check_run",
                    check_run("acme/during", HEAD).as_bytes(),
                );
            }
        }
    });
    let (status, _) = signed(
        &s,
        "check_run",
        &check_run("acme/during", HEAD),
        "guid-during",
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(observer.signalled().await);

    serve(&s, &observer).await;
    assert_eq!(head_reads(&sent(&http)), vec![HEAD.to_owned()]);
    assert_one_hint(&observer, HEAD).await;

    // A follow-up hint for the same head with jobs already listed waits out HEAD_COOLDOWN under the
    // fixed test clock instead of immediately hitting GitHub again.
    let done = sent(&http).len();
    assert!(
        observer.serve_requests(&s.github_api).await.is_some(),
        "follow-up waits out cooldown"
    );
    assert_eq!(sent(&http).len(), done);
    assert!(observer.wants(REPOSITORY, HEAD));
}

#[laravel::test(app = testing)]
async fn invalid_signature_duplicate_guid_and_other_events_produce_no_hint(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = github(|_| {});
    let observer = observer().await;
    let body = check_run("acme/none", HEAD);

    for bad in [None, Some(signature(b"{}")), Some("sha256=00".into())] {
        let (status, res) = deliver_with_guid(&s, "check_run", &body, bad, Some("guid-bad")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(res["error"]["code"], "github.signature_invalid");
    }
    assert_no_hint(&observer).await;

    let first = signed(&s, "check_run", &body, "guid-dup").await;
    assert_scheduled("check_run", &first);
    assert_one_hint(&observer, HEAD).await;
    serve(&s, &observer).await;
    assert_no_hint(&observer).await;
    let again = signed(&s, "check_run", &body, "guid-dup").await;
    assert_eq!(again.0, StatusCode::OK);
    assert_eq!(again.1["data"]["handled"], "duplicate");
    assert_no_hint(&observer).await;

    // Other event kinds, a deleted ref, a foreign repository and a body without a head never hint.
    let status = json!({"sha": HEAD, "state": "success", "context": "CI",
        "repository": {"id": REPOSITORY, "full_name": "acme/none"}})
    .to_string();
    let pull_request = json!({"action": "synchronize", "pull_request": {"head": {"sha": HEAD}},
        "repository": {"id": REPOSITORY, "full_name": "acme/none"}})
    .to_string();
    let deleted = json!({"ref": "refs/heads/gone", "after": "0".repeat(40), "deleted": true,
        "repository": {"id": REPOSITORY, "full_name": "acme/none"}})
    .to_string();
    let foreign = json!({"action": "completed", "repository": {"id": 42, "full_name": "acme/none"},
        "check_run": {"name": "CI", "head_sha": HEAD, "conclusion": "failure"}})
    .to_string();
    let headless =
        json!({"action": "completed", "repository": {"id": REPOSITORY, "full_name": "acme/none"},
        "check_run": {"name": "CI", "conclusion": "failure"}})
        .to_string();
    let check_run_created = json!({"action": "created",
        "repository": {"id": REPOSITORY, "full_name": "acme/none"},
        "check_run": {"name": "CI", "head_sha": HEAD}})
    .to_string();
    let check_run_in_progress = json!({"action": "in_progress",
        "repository": {"id": REPOSITORY, "full_name": "acme/none"},
        "check_run": {"name": "CI", "head_sha": HEAD}})
    .to_string();
    let check_run_green = json!({"action": "completed",
        "repository": {"id": REPOSITORY, "full_name": "acme/none"},
        "check_run": {"name": "CI", "head_sha": HEAD, "conclusion": "success"}})
    .to_string();
    let check_suite_rerequested = json!({"action": "rerequested",
        "repository": {"id": REPOSITORY, "full_name": "acme/none"},
        "check_suite": {"head_sha": HEAD}})
    .to_string();
    for (n, (event, body)) in [
        ("status", status.as_str()),
        ("pull_request", pull_request.as_str()),
        ("workflow_job", headless.as_str()),
        ("push", deleted.as_str()),
        ("check_run", foreign.as_str()),
        ("check_run", headless.as_str()),
        ("check_run", check_run_created.as_str()),
        ("check_run", check_run_in_progress.as_str()),
        ("check_run", check_run_green.as_str()),
        ("check_suite", check_suite_rerequested.as_str()),
        ("ping", "{}"),
    ]
    .into_iter()
    .enumerate()
    {
        let (status, _) = signed(&s, event, body, &format!("guid-other-{n}")).await;
        assert!(status.is_success(), "{event}");
        assert_no_hint(&observer).await;
    }
    assert_eq!(
        head_reads(&sent(&http)),
        vec![HEAD.to_owned()],
        "only the first delivery hinted"
    );
}

/// The same deliveries, replies and deploy reactions whether or not the observer works.
async fn assert_reply_and_reactions_unchanged(s: &TestState, repository: &str) {
    let deliveries = [
        ("push", push(repository, HEAD)),
        ("check_run", check_run(repository, HEAD)),
        ("check_suite", check_suite(repository, HEAD)),
    ];
    let mut replies = Vec::new();
    for (event, body) in &deliveries {
        let guid = format!("{repository}-{event}");
        replies.push(signed(s, event, body, &guid).await);
        assert!(gdb::has_delivery(&guid).await.unwrap());
    }
    assert_scheduled("push", &replies[0]);
    assert_scheduled("check_run", &replies[1]);
    assert_eq!(
        replies[2],
        (
            StatusCode::ACCEPTED,
            json!({"data": {"event": "check_suite", "handled": "ignored"}})
        )
    );
    assert_eq!(
        deploy_signals(repository),
        vec![
            format!("push main {HEAD}"),
            format!("check_run CI {HEAD} failure"),
        ]
    );
}

#[laravel::test(app = testing_without_observer)]
async fn without_an_observer_the_webhook_reply_and_reactions_are_unchanged(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let http = client::fake().prevent_stray_requests();
    assert!(
        laravel::container::resolve::<ActionsObserver>()
            .await
            .is_err()
    );
    assert_reply_and_reactions_unchanged(&s, "acme/no-observer").await;
    http.assert_nothing_sent();
}

#[laravel::test(app = testing)]
async fn an_observer_error_leaves_the_webhook_reply_and_reactions_unchanged(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let observer = observer().await;
    // GitHub fails every read the observer makes.
    let http = client::fake()
        .with("api.github.com/*", client::response().status(502))
        .prevent_stray_requests();
    assert_reply_and_reactions_unchanged(&s, "acme/failing").await;
    assert_one_hint(&observer, HEAD).await;
    serve(&s, &observer).await;
    assert!(!sent(&http).is_empty());
    assert_eq!(store::attempt(REPOSITORY, RUN, 1).await.unwrap(), None);
    // The failed pass changes nothing the next delivery answers.
    let again = signed(
        &s,
        "push",
        &push("acme/failing", OTHER_HEAD),
        "failing-again",
    )
    .await;
    assert_scheduled("push", &again);
}

#[laravel::test(app = testing)]
async fn a_hint_while_the_initial_scan_is_incomplete_refreshes_exactly_that_head(app: Application) {
    let s = state(&app).await;
    store_app_with_secret(TEST_KEY, Some(WEBHOOK_SECRET)).await;
    let observer = observer().await;
    let http = github(|_| {});
    // Startup: the source is known but no full reconciliation has completed.
    store::add_source(
        REPOSITORY,
        ORBIT.installation_id,
        OBSERVER_NOW - TimeDelta::minutes(3),
    )
    .await
    .unwrap();
    let (_, before) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    assert_eq!(
        before["data"]["actions_observation"][0]["last_reconciled_at"],
        Value::Null
    );

    let reply = signed(
        &s,
        "check_run",
        &check_run("acme/startup", HEAD),
        "guid-startup",
    )
    .await;
    assert_scheduled("check_run", &reply);
    assert_one_hint(&observer, HEAD).await;
    serve(&s, &observer).await;

    let token = "POST /app/installations/164772419/access_tokens".to_owned();
    let mut pass = sent(&http);
    assert_eq!(pass.remove(0), token);
    assert_eq!(pass.len(), 2, "{pass:?}");
    assert!(
        pass[0].starts_with(&format!(
            "GET /repositories/1486801149/actions/runs?head_sha={HEAD}"
        )),
        "{pass:?}"
    );
    assert!(
        pass[1].starts_with("GET /repositories/1486801149/actions/runs/501/attempts/1/jobs"),
        "{pass:?}"
    );

    let attempt = store::attempt(REPOSITORY, RUN, 1).await.unwrap().unwrap();
    assert_eq!(attempt.head_sha, HEAD);
    assert_eq!(attempt.status, store::Status::Queued);
    assert_eq!(attempt.read_at, OBSERVER_NOW);
    let source = store::source(REPOSITORY).await.unwrap().unwrap();
    assert_eq!(
        source.last_reconciled_at, None,
        "a head read is no reconciliation"
    );

    let (_, after) = call(&s, Method::GET, "/api/v1/github/app", None).await;
    for field in [
        "webhook_events_ok",
        "missing_events",
        "events",
        "installations_status",
    ] {
        assert_eq!(after["data"][field], before["data"][field], "{field}");
    }
    let observed = &after["data"]["actions_observation"][0];
    assert_eq!(observed["repository_id"], REPOSITORY);
    assert_eq!(observed["last_reconciled_at"], Value::Null);
    assert_eq!(observed["active_attempts"], 1);
}
