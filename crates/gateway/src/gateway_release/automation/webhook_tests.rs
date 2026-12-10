use axum::http::{Method, StatusCode};
use hmac::{Hmac, Mac};
use laravel::{Application, http::client};
use orbit_gateway_test_support::{
    github::{TEST_KEY, store_app, store_app_with_secret},
    instances::serving,
};
use serde_json::{Value, json};
use sha2::Sha256;

use super::*;
use crate::{
    api::tests::{GatewayRequests, TestState, call, record_serving, state as gateway_state},
    db::instances as idb,
    operations::auto_deploy::AutoDeployWake,
};

const SECRET: &str = "whsec-auto-deploy-test";
const LIVE: &str = "2222222222222222222222222222222222222222";
const HEAD: &str = "3333333333333333333333333333333333333333";
const REPO: &str = "A/SHOP";

async fn signed(
    app: &Application,
    guid: &str,
    event: &str,
    repository: &str,
    mut payload: Value,
) -> (StatusCode, Value) {
    payload["repository"] = json!({"full_name": repository});
    let body = payload.to_string();
    let mut mac = Hmac::<Sha256>::new_from_slice(SECRET.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    let signature = data_encoding::HEXLOWER.encode(&mac.finalize().into_bytes());
    let response = app
        .request(Method::POST, "/api/v1/github/webhook")
        .header("X-GitHub-Delivery", guid)
        .header("X-GitHub-Event", event)
        .header("X-Hub-Signature-256", format!("sha256={signature}"))
        .body(body)
        .await;
    (
        response.status(),
        serde_json::from_str(&response.text()).unwrap(),
    )
}

fn accepted(response: (StatusCode, Value), event: &str, handled: &str) {
    assert_eq!(response.0, StatusCode::ACCEPTED, "{}", response.1);
    assert_eq!(
        response.1["data"],
        json!({"event": event, "handled": handled})
    );
}

fn token(permissions: Value) -> Value {
    json!({
        "token": "ghs_webhook_fixture",
        "expires_at": (Utc::now() + chrono::TimeDelta::minutes(59)).to_rfc3339(),
        "permissions": permissions,
    })
}

async fn production(s: &TestState, merge_check: Option<&str>) -> i64 {
    let id = serving(s).await;
    idb::set_merge_check(id, merge_check, Utc::now())
        .await
        .unwrap();
    idb::set_auto_deploy(id, true, 0, Utc::now()).await.unwrap();
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    let events: Vec<_> = db::github::AUTO_DEPLOY_EVENTS
        .iter()
        .map(|event| (*event).to_owned())
        .collect();
    db::github::observe_webhook_events(77, Some(&events))
        .await
        .unwrap();

    id
}

async fn assert_admitted(id: i64) {
    let instance = idb::get(id).await.unwrap().unwrap();
    let last = instance.auto_deploy.state.unwrap();
    assert_eq!(last["result"], "started");
    let operation = last["operation"].as_str().unwrap().parse().unwrap();
    let op = db::get_operation(operation).await.unwrap().unwrap();
    assert_eq!(op.kind, "instance.deploy");
    assert_eq!(
        op.input,
        json!({"instance_id": id, "commit": HEAD, "origin": "automatic"})
    );
}

#[laravel::test(app = crate::app::testing)]
async fn signed_push_queues_only_a_matching_branch_and_repository(app: Application) {
    let s = gateway_state(&app).await;
    let id = production(&s, None).await;
    let wake = app.resolve::<AutoDeployWake>().await;
    let http = client::fake()
        .with("api.github.com/repos/a/shop/installation", json!({"id": 8}))
        .with(
            "api.github.com/app/installations/8/access_tokens",
            token(json!({"contents": "read", "metadata": "read"})),
        )
        .with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            client::sequence()
                .push(json!({"object": {"sha": LIVE, "type": "commit"}}))
                .push(503u16)
                .when_empty(json!({"object": {"sha": HEAD, "type": "commit"}})),
        )
        .prevent_stray_requests();
    assert!(wake.run_notified(&s).await);
    let reads = http.recorded().len();

    for (guid, repo, git_ref, deleted, sha) in [
        ("other-repo", "a/other", "refs/heads/main", false, HEAD),
        ("other-branch", REPO, "refs/heads/develop", false, HEAD),
        ("deleted", REPO, "refs/heads/main", true, HEAD),
        (
            "zero-sha",
            REPO,
            "refs/heads/main",
            false,
            "0000000000000000000000000000000000000000",
        ),
        ("tag", REPO, "refs/tags/main", false, HEAD),
    ] {
        let payload = json!({"ref": git_ref, "deleted": deleted, "after": sha});
        accepted(
            signed(&app, guid, "push", repo, payload).await,
            "push",
            "ignored",
        );
        assert!(!wake.run_notified(&s).await);
    }

    let payload = json!({"ref": "refs/heads/main", "after": HEAD});
    accepted(
        signed(&app, "main", "push", REPO, payload.clone()).await,
        "push",
        "scheduled",
    );
    assert_eq!(
        http.recorded().len(),
        reads,
        "the receiver does no GitHub reads"
    );
    let duplicate = signed(&app, "main", "push", REPO, payload).await;
    assert_eq!(duplicate.0, StatusCode::OK);
    assert_eq!(duplicate.1["data"]["handled"], "duplicate");
    assert!(wake.run_notified(&s).await);
    assert_admitted(id).await;
}

#[laravel::test(app = crate::app::testing)]
async fn completed_checks_bypass_a_failed_gate_cache(app: Application) {
    let s = gateway_state(&app).await;
    let id = production(&s, Some("ci")).await;
    let wake = app.resolve::<AutoDeployWake>().await;
    let checks = |conclusion| {
        json!({"total_count": 1, "check_runs": [{
            "id": 1, "name": "ci", "head_sha": HEAD, "app": {"slug": "github-actions"},
            "status": "completed", "conclusion": conclusion,
        }]})
    };
    let http = client::fake()
        .with("api.github.com/repos/a/shop/installation", json!({"id": 8}))
        .with(
            "api.github.com/app/installations/8/access_tokens",
            client::sequence()
                .push(token(json!({"contents": "read", "metadata": "read"})))
                .push(token(json!({"checks": "read", "metadata": "read"}))),
        )
        .with(
            "api.github.com/repos/a/shop/git/ref/heads/main",
            json!({"object": {"sha": HEAD, "type": "commit"}}),
        )
        .with(
            "api.github.com/repos/a/shop/commits?*",
            json!([
                {"sha": HEAD, "parents": [{"sha": LIVE}]}, {"sha": LIVE, "parents": []},
            ]),
        )
        .with(
            "api.github.com/repos/a/shop/compare/*",
            json!({"status": "ahead"}),
        )
        .with(
            "api.github.com/repos/a/shop/commits/*/check-runs?*",
            client::sequence()
                .push(checks("failure"))
                .push(checks("failure"))
                .push(checks("success")),
        )
        .prevent_stray_requests();
    let reads = || {
        http.recorded()
            .iter()
            .filter(|(request, _)| request.url().contains("check-runs?"))
            .count()
    };

    assert!(wake.run_notified(&s).await);
    let cache = idb::get(id)
        .await
        .unwrap()
        .unwrap()
        .auto_deploy
        .state
        .unwrap();
    assert_eq!(cache["result"], "gate_failed");
    assert!(
        cache["gate_recheck_at"]
            .as_str()
            .unwrap()
            .parse::<DateTime<Utc>>()
            .unwrap()
            > Utc::now()
    );
    assert_eq!(reads(), 1);

    let suite = json!({"action": "completed", "check_suite": {
        "head_branch": "main", "head_sha": HEAD, "conclusion": "failure",
    }});
    accepted(
        signed(&app, "suite", "check_suite", REPO, suite).await,
        "check_suite",
        "scheduled",
    );
    assert_eq!(reads(), 1);
    assert!(wake.run_notified(&s).await);
    assert_eq!(reads(), 2);

    let run = json!({"action": "completed", "check_run": {
        "check_suite": {"head_branch": "main"}, "name": "ci", "head_sha": HEAD, "conclusion": "success",
    }});
    accepted(
        signed(&app, "run", "check_run", REPO, run).await,
        "check_run",
        "scheduled",
    );
    assert_eq!(reads(), 2);
    assert!(wake.run_notified(&s).await);
    assert_eq!(reads(), 3);
    assert_admitted(id).await;
}

#[laravel::test(app = crate::app::testing)]
async fn release_checks_wake_the_worker_and_admit_a_release(app: Application) {
    record_serving().await;
    let s = gateway_state(&app).await;
    let release = super::super::service().await.unwrap();
    let repo = "HardImpactDev/ORBIT";
    store_app_with_secret(TEST_KEY, Some(SECRET)).await;
    let (status, _) = call(
        &s,
        Method::POST,
        "/api/v1/gateway/release-automation/enable",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(futures::poll!(std::pin::pin!(release.wake.notified())).is_ready());
    let suite = |branch| {
        json!({"action": "completed", "check_suite": {
            "head_branch": branch, "head_sha": HEAD, "conclusion": "success",
        }})
    };
    let run = json!({"action": "completed", "check_run": {
        "name": "Required checks", "head_sha": HEAD, "conclusion": "success",
    }});
    accepted(
        signed(&app, "other-repo", "check_run", "other/orbit", run.clone()).await,
        "check_run",
        "ignored",
    );
    accepted(
        signed(&app, "other-branch", "check_suite", repo, suite("develop")).await,
        "check_suite",
        "ignored",
    );
    assert!(futures::poll!(std::pin::pin!(release.wake.notified())).is_pending());
    for (event, payload) in [
        ("check_suite", suite("main")),
        (
            "release",
            json!({"action": "edited", "release": {"tag_name": "builds-main"}}),
        ),
        ("check_run", run),
    ] {
        let mut fallback = None;
        let mut next = std::pin::pin!(wait(&release.wake, &mut fallback, true));
        assert!(futures::poll!(&mut next).is_pending());
        accepted(
            signed(&app, event, event, repo, payload).await,
            event,
            "scheduled",
        );
        assert!(futures::poll!(&mut next).is_ready());
    }

    time::pause();
    let op = tick_gateway(
        &s,
        || Some(LIVE.into()),
        async |live, _| {
            assert_eq!(live, LIVE);
            let mut first = true;
            github::retry_webhook_read(
                || {
                    std::future::ready(if std::mem::take(&mut first) {
                        Err(github::GitHubError::Unavailable)
                    } else {
                        Ok(Inspection {
                            head: HEAD.into(),
                            green: Some(HEAD.into()),
                        })
                    })
                },
                |error| *error == github::GitHubError::Unavailable,
            )
            .await
        },
    )
    .await
    .unwrap()
    .unwrap();
    let record = records::by_operation(op.id).await.unwrap().unwrap();
    assert_eq!(record.trigger, Trigger::Auto);
    assert_eq!(record.sha, HEAD);
}

#[laravel::test(app = crate::app::testing)]
async fn setting_and_clearing_the_webhook_switches_worker_modes(app: Application) {
    use db::github as gdb;

    let s = gateway_state(&app).await;
    let deploy = app.resolve::<AutoDeployWake>().await;
    let release = super::super::service().await.unwrap();
    store_app(TEST_KEY).await;
    let release_ready = async || {
        gdb::webhook_events_ready(gdb::RELEASE_EVENTS)
            .await
            .unwrap()
    };
    let deploy_ready = async || {
        gdb::webhook_events_ready(gdb::AUTO_DEPLOY_EVENTS)
            .await
            .unwrap()
    };
    assert!(!release_ready().await && !deploy_ready().await);
    assert!(deploy.run_notified(&s).await);
    assert!(futures::poll!(std::pin::pin!(release.wake.notified())).is_ready());

    gdb::set_webhook(77, SECRET, "hooks.example.com", 1, Utc::now())
        .await
        .unwrap();
    assert!(!release_ready().await && !deploy_ready().await);
    gdb::observe_webhook_events(77, Some(&[])).await.unwrap();
    assert!(!release_ready().await && !deploy_ready().await);
    let events = |events: &[&str]| {
        events
            .iter()
            .map(|event| (*event).to_owned())
            .collect::<Vec<_>>()
    };
    gdb::observe_webhook_events(77, Some(&events(gdb::RELEASE_EVENTS)))
        .await
        .unwrap();
    assert!(release_ready().await && !deploy_ready().await);
    gdb::observe_webhook_events(77, Some(&events(gdb::AUTO_DEPLOY_EVENTS)))
        .await
        .unwrap();
    assert!(!release_ready().await && deploy_ready().await);
    gdb::observe_webhook_events(77, Some(&events(gdb::DEPLOYMENT_EVENTS)))
        .await
        .unwrap();
    let configured = release_ready().await;
    assert!(configured && deploy_ready().await);
    assert!(deploy.run_notified(&s).await);
    assert!(futures::poll!(std::pin::pin!(release.wake.notified())).is_ready());

    // The timer already exists when a webhook takes over from fallback polling.
    let mut fallback = Some(time::interval_at(Instant::now() + PERIOD, PERIOD));
    {
        let mut next = std::pin::pin!(wait(&release.wake, &mut fallback, configured));
        assert!(futures::poll!(&mut next).is_pending());
    }
    assert!(fallback.is_none());

    let (status, result) = call(&s, Method::DELETE, "/api/v1/github/app/webhook", None).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    let configured = release_ready().await;
    assert!(!configured && !deploy_ready().await);
    assert!(deploy.run_notified(&s).await);
    assert!(futures::poll!(std::pin::pin!(release.wake.notified())).is_ready());

    let mut next = std::pin::pin!(wait(&release.wake, &mut fallback, configured));
    assert!(futures::poll!(&mut next).is_pending());
}

#[tokio::test(start_paused = true)]
async fn release_wait_has_a_five_minute_timer_only_without_webhooks() {
    let wake = Notify::new();
    let mut fallback = None;
    let start = Instant::now();
    wait(&wake, &mut fallback, false).await;
    assert_eq!(start.elapsed(), PERIOD);
    let mut event = std::pin::pin!(wait(&wake, &mut fallback, true));
    assert!(futures::poll!(&mut event).is_pending());
    time::advance(2 * PERIOD).await;
    assert!(futures::poll!(&mut event).is_pending());
    wake.notify_one();
    assert!(futures::poll!(&mut event).is_ready());
}
