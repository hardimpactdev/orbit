//! A saved Orbit remote session connects only after the Hub confirms the matching held session.
//!
//! Mac and iPhone restore a saved Conn session through
//! `OrbitFleetClient::resolve_environment_connect_for`. A fake Hub answers from
//! `contracts/conn-session.json` or in the same shape. A connection opens only with the plan the
//! client returns. A saved bearer never opens one: no Hub answer other than the matching held
//! session yields a plan, and the client sends nothing but the held-session read.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers panic as the assertion"
)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_orbit::hub::{BoxFuture, HubError, HubRequest, HubResponse, HubTransport};
use conn_orbit::{EnvironmentConnectPlan, HeldSessionRequest, OrbitFleetClient, ProfileError};
use serde_json::{Value, json};

/// Orbit's reauthorization policy keeping a restored remote alive (plan 227, 2B-8).
#[path = "restored_remote/reauthorization.rs"]
mod reauthorization;

const ENV: &str = "env-default";
const OTHER: &str = "env-other";
const OP: &str = "00000000-0000-4000-8000-000000000001";
/// The bearer a device saved from an earlier session. No answer may turn it into a connection.
const SAVED_BEARER: &str = "saved-bearer-from-an-old-link";

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contracts/conn-session.json"
    );
    serde_json::from_str(&std::fs::read_to_string(path).expect("conn-session.json"))
        .expect("the contract is JSON")
}

fn case(name: &str) -> Reply {
    let contract = contract();
    let status = u16::try_from(contract[name]["status"].as_u64().unwrap()).unwrap();
    Reply::Answer(status, contract[name]["answer"].to_string())
}

fn session_path(environment: &str) -> String {
    format!("/environments/{environment}/session")
}

fn held(environment: &str, token: &str) -> Reply {
    Reply::Answer(
        200,
        json!({"data": {
            "environment_id": environment, "url": "http://10.44.0.5:3800",
            "token_type": "Bearer", "access_token": token, "expires_at": null
        }})
        .to_string(),
    )
}

fn refusal(status: u16, code: &str) -> Reply {
    Reply::Answer(
        status,
        json!({"error": {"code": code, "message": "refused"}}).to_string(),
    )
}

/// A hold Operation in the Hub's shape with `status`.
fn operation(status: &str) -> Value {
    json!({"data": {
        "id": OP, "node": "dev", "kind": "conn.session_hold",
        "input": {"held_id": 1, "instance_id": 1, "consumer": "phone"},
        "status": status, "result": null, "error": null, "error_code": null,
        "created_at": "2026-01-01T00:00:00+00:00", "finished_at": null,
        "poll_after_seconds": 2
    }})
}

enum Reply {
    Answer(u16, String),
    Fail(HubError),
    /// Never answers.
    Hang,
}

/// Answers each path with its next scripted reply and records every request.
#[derive(Default)]
struct FakeHub {
    replies: Mutex<Vec<(String, VecDeque<Reply>)>>,
    seen: Mutex<Vec<String>>,
}

impl FakeHub {
    fn new(script: impl IntoIterator<Item = (String, Reply)>) -> Arc<Self> {
        let hub = Self::default();
        {
            let mut replies = hub.replies.lock().unwrap();
            for (path, reply) in script {
                match replies.iter_mut().find(|(known, _)| *known == path) {
                    Some((_, queue)) => queue.push_back(reply),
                    None => replies.push((path, VecDeque::from([reply]))),
                }
            }
        }
        Arc::new(hub)
    }

    fn seen(&self) -> Vec<String> {
        self.seen.lock().unwrap().clone()
    }
}

impl HubTransport for FakeHub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        self.seen.lock().unwrap().push(request.path.clone());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(path, _)| *path == request.path)
            .and_then(|(_, queue)| queue.pop_front());
        Box::pin(async move {
            match reply {
                Some(Reply::Answer(status, body)) => Ok(HubResponse { status, body }),
                Some(Reply::Fail(error)) => Err(error),
                Some(Reply::Hang) => std::future::pending().await,
                None => Err(HubError::Network("unscripted request".to_owned())),
            }
        })
    }
}

/// Opens connections the way Mac and iPhone do: only with a confirmed plan.
#[derive(Default)]
struct Connector {
    opened: AtomicUsize,
    last: Mutex<Option<EnvironmentConnectPlan>>,
}

impl Connector {
    fn open(&self, plan: EnvironmentConnectPlan) {
        self.opened.fetch_add(1, Ordering::SeqCst);
        *self.last.lock().unwrap() = Some(plan);
    }

    fn opened(&self) -> usize {
        self.opened.load(Ordering::SeqCst)
    }
}

/// Restores a saved session for `request`: resolves, then connects only with the plan.
async fn restore(
    hub: &Arc<FakeHub>,
    request: HeldSessionRequest,
    connector: &Connector,
) -> Result<(), ProfileError> {
    let client = OrbitFleetClient::new(Arc::clone(hub) as Arc<dyn HubTransport>);
    let plan = client.resolve_environment_connect_for(request).await?;
    connector.open(plan);
    Ok(())
}

/// The Hub lists the saved environment, as a device that saved `SAVED_BEARER` remembers.
fn fleet_listing(environment: &str) -> Vec<(String, Reply)> {
    let rows = |data: Value| Reply::Answer(200, json!({ "data": data }).to_string());
    vec![
        ("/nodes".to_owned(), rows(json!([]))),
        (
            "/instances".to_owned(),
            rows(json!([{
                "id": 1, "name": "default", "status": "active", "power": "awake",
                "conn": {"environment_id": environment, "url": "http://10.44.0.5:3800"}
            }])),
        ),
        ("/projects".to_owned(), rows(json!([]))),
    ]
}

/// Every request went to the held-session read or its Operation: no fleet read, no probe.
fn assert_only_hub_reads(hub: &FakeHub, environment: &str) {
    let session = session_path(environment);
    let operation = format!("/operations/{OP}");
    for path in hub.seen() {
        assert!(
            path == session || path == operation,
            "only the held session is read, saw {path}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_saved_session_without_hub_confirmation_opens_nothing() {
    let unknown_state = || {
        vec![
            (
                session_path(ENV),
                Reply::Answer(202, operation("running").to_string()),
            ),
            (
                format!("/operations/{OP}"),
                Reply::Answer(200, operation("mystery").to_string()),
            ),
        ]
    };
    let cases: Vec<(&str, Vec<(String, Reply)>)> = vec![
        (
            "401",
            vec![(session_path(ENV), refusal(401, "conn.unauthorized"))],
        ),
        (
            "403",
            vec![(session_path(ENV), refusal(403, "conn.forbidden"))],
        ),
        (
            "404",
            vec![(
                session_path(ENV),
                refusal(404, "conn.environment_not_found"),
            )],
        ),
        ("500", vec![(session_path(ENV), refusal(500, "internal"))]),
        (
            "502",
            vec![(
                session_path(ENV),
                Reply::Answer(502, "<html>bad gateway</html>".to_owned()),
            )],
        ),
        (
            "503",
            vec![(session_path(ENV), refusal(503, "conn.unavailable"))],
        ),
        (
            "withdrawn",
            vec![(session_path(ENV), case("environment_unavailable"))],
        ),
        (
            "malformed operation",
            vec![(
                session_path(ENV),
                Reply::Answer(202, json!({"data": {"id": "nope"}}).to_string()),
            )],
        ),
        (
            "malformed session",
            vec![(session_path(ENV), Reply::Answer(200, "{}".to_owned()))],
        ),
        ("unknown state", unknown_state()),
        (
            "mismatched environment",
            vec![(session_path(ENV), held(OTHER, "theirs"))],
        ),
        (
            "failed hold",
            vec![
                (session_path(ENV), case("pending")),
                (format!("/operations/{OP}"), case("failed")),
            ],
        ),
    ];
    for (name, mut script) in cases {
        // The device still remembers the environment and its bearer; neither may stand in.
        script.extend(fleet_listing(ENV));
        let hub = FakeHub::new(script);
        let connector = Connector::default();
        let result = restore(&hub, HeldSessionRequest::new(ENV), &connector).await;
        assert!(result.is_err(), "{name}: refused, got a plan");
        assert_eq!(connector.opened(), 0, "{name}: no connection");
        assert_only_hub_reads(&hub, ENV);
        assert!(
            !format!("{result:?}").contains(SAVED_BEARER),
            "{name}: the saved bearer never appears"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_hub_never_falls_back_to_a_cached_bearer() {
    for reply in [
        Reply::Fail(HubError::Network("connection refused".to_owned())),
        Reply::Fail(HubError::Timeout),
        Reply::Hang,
    ] {
        let mut script = vec![(session_path(ENV), reply)];
        script.extend(fleet_listing(ENV));
        let hub = FakeHub::new(script);
        let connector = Connector::default();
        let request = HeldSessionRequest::new(ENV).with_limit(Duration::from_secs(5));
        let error = restore(&hub, request, &connector)
            .await
            .expect_err("no confirmation, no connection");
        assert!(
            matches!(
                &error,
                ProfileError::Unreachable(_) | ProfileError::Hub { status: 504, .. }
            ),
            "{error:?}"
        );
        assert_eq!(connector.opened(), 0);
        assert_only_hub_reads(&hub, ENV);
    }
}

#[tokio::test(start_paused = true)]
async fn the_confirmed_matching_session_opens_exactly_one_connection() {
    let scripts = [
        vec![(session_path(ENV), case("held"))],
        // A hold Operation, then the session it holds.
        vec![
            (session_path(ENV), case("pending")),
            (format!("/operations/{OP}"), case("succeeded")),
            (session_path(ENV), case("held")),
        ],
        // Node access was changing: read again.
        vec![
            (session_path(ENV), case("session_pending")),
            (session_path(ENV), case("held")),
        ],
    ];
    for script in scripts {
        let hub = FakeHub::new(script);
        let connector = Connector::default();
        restore(
            &hub,
            HeldSessionRequest::new(ENV).with_instance_id(Some(1)),
            &connector,
        )
        .await
        .expect("confirmed");
        assert_eq!(connector.opened(), 1);
        let plan = connector.last.lock().unwrap().clone().unwrap();
        assert_eq!(plan.environment_id(), ENV);
        assert_eq!(plan.server_url().as_str(), "http://10.44.0.5:3800/");
        assert_eq!(
            plan.bearer(),
            "fixture-token",
            "the Hub's bearer, never a saved one"
        );
        assert!(!format!("{plan:?}").contains("fixture-token"), "redacted");
        assert_only_hub_reads(&hub, ENV);
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_read_opens_nothing_and_the_next_confirmation_opens_one() {
    let hub = FakeHub::new([
        (session_path(ENV), Reply::Hang),
        (session_path(ENV), case("held")),
    ]);
    let client = OrbitFleetClient::new(Arc::clone(&hub) as Arc<dyn HubTransport>);
    let connector = Connector::default();
    let cancelled = client
        .resolve_environment_connect_until(
            HeldSessionRequest::new(ENV),
            tokio::time::sleep(Duration::from_secs(1)),
        )
        .await;
    assert!(
        matches!(&cancelled, Err(ProfileError::Hub { code, .. }) if code == "conn.session_cancelled"),
        "{cancelled:?}"
    );
    assert_eq!(connector.opened(), 0, "a cancelled read opens nothing");

    let plan = client
        .resolve_environment_connect_until(HeldSessionRequest::new(ENV), std::future::pending())
        .await
        .expect("confirmed");
    connector.open(plan);
    assert_eq!(connector.opened(), 1);
    assert_only_hub_reads(&hub, ENV);
}

#[tokio::test(start_paused = true)]
async fn a_changed_target_connects_only_to_the_environment_the_hub_confirms() {
    // The device asks for its saved environment, the Hub answers for another one: nothing.
    let hub = FakeHub::new([
        (session_path(ENV), held(OTHER, "theirs")),
        (session_path(OTHER), held(OTHER, "theirs")),
    ]);
    let connector = Connector::default();
    restore(&hub, HeldSessionRequest::new(ENV), &connector)
        .await
        .expect_err("another environment's session");
    assert_eq!(connector.opened(), 0);

    // The user switches to the other environment: one connection, with its own session.
    restore(&hub, HeldSessionRequest::new(OTHER), &connector)
        .await
        .expect("confirmed");
    assert_eq!(connector.opened(), 1);
    let plan = connector.last.lock().unwrap().clone().unwrap();
    assert_eq!((plan.environment_id(), plan.bearer()), (OTHER, "theirs"));

    // A hold for another Instance than the one the caller expects opens nothing either.
    let hub = FakeHub::new([(session_path(ENV), case("pending"))]);
    restore(
        &hub,
        HeldSessionRequest::new(ENV).with_instance_id(Some(7)),
        &connector,
    )
    .await
    .expect_err("hold for another Instance");
    assert_eq!(connector.opened(), 1);
}
