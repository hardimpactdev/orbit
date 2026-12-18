//! End-to-end regression tests for auth-rejection recovery on both the primary Orbit connection
//! and linked Orbit environments.
//!
//! When `conn-server` rejects a stored bearer with HTTP 401/403 (e.g. a legacy `one-time-token`
//! session rejected by `may_enter()`), `conn-client` records `Connection::auth_rejected() == true`
//! and emits `ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE)`. `conn-app` must:
//! - recognize both `Connection::auth_rejected()` / `AUTH_REJECTED_MESSAGE` and legacy
//!   `401`/`auth`/`unauthorized` error strings;
//! - evict the stale bearer from `orbit-sessions.json`;
//! - automatically re-pair through Orbit Gateway (primary immediately via held session, linked via
//!   planner + `pair_linked`); and
//! - avoid hot-looping when a freshly-paired bearer is also rejected (primary stops after one
//!   automatic re-pair; linked records exponential `PairFailure` backoff).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use conn_client::{
    AUTH_REJECTED_MESSAGE, ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig,
    StartOptions,
};
use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod};
use conn_desktop::orbit::{
    GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitFleet, OrbitServerTarget,
    OrbitTargetKind, OrbitTargetStatus,
};
use futures::StreamExt;
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

use super::ConnApp;
use super::connection::is_auth_failure;
use crate::live::RT;
use crate::orbit_sync::held_session_gateway;
use crate::ui_tests::mount_app;

const SETTLE: Duration = Duration::from_secs(10);

struct Installed {
    environment: String,
}

impl Installed {
    fn new(environment: &str, gateway: &Arc<ScriptedGateway>) -> Self {
        let transport: Arc<dyn GatewayTransport> = Arc::clone(gateway) as Arc<dyn GatewayTransport>;
        held_session_gateway::install(environment, transport);
        Self {
            environment: environment.to_owned(),
        }
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        held_session_gateway::clear(&self.environment);
    }
}

struct ScriptedGateway {
    environment: String,
    answers: Mutex<VecDeque<(u16, Value)>>,
    seen_paths: Mutex<Vec<String>>,
}

impl ScriptedGateway {
    fn new(environment: &str, answers: Vec<(u16, Value)>) -> Self {
        Self {
            environment: environment.to_owned(),
            answers: Mutex::new(answers.into()),
            seen_paths: Mutex::default(),
        }
    }

    fn seen_count(&self) -> usize {
        self.seen_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl GatewayTransport for ScriptedGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let session_path = format!("/environments/{}/session", self.environment);
        self.seen_paths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.path.clone());
        let answer = if request.method == GatewayMethod::Get
            && !request.root
            && request.path == session_path
        {
            self.answers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
        } else {
            None
        };
        Box::pin(async move {
            let (status, body) = answer.unwrap_or_else(|| {
                (
                    404,
                    json!({"error": {"code": "not_found", "message": "unexpected request"}}),
                )
            });
            Ok(GatewayResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

fn held_session_answer(environment: &str, url: &url::Url, token: &str) -> (u16, Value) {
    (
        200,
        json!({
            "data": {
                "environment_id": environment,
                "url": url.as_str(),
                "access_token": token,
                "token_type": "Bearer",
                "session_id": "sess-fresh-1",
                "expires_at": "2099-01-01T00:00:00Z"
            }
        }),
    )
}

fn node(id: &str, url: &url::Url) -> OrbitServerTarget {
    OrbitServerTarget {
        server_id: id.to_owned(),
        label: id.to_owned(),
        url: url.to_string(),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: id.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    }
}

/// Spawns a local WebSocket server that accepts only `Bearer <accepted_token>` (when `Some`) and
/// rejects every other handshake with HTTP `reject_status` (401 or 403).
#[expect(
    clippy::result_large_err,
    reason = "tokio_tungstenite::accept_hdr_async callback requires ErrorResponse"
)]
fn spawn_auth_ws_server(accepted_token: Option<&'static str>, reject_status: u16) -> url::Url {
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local test server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let expected_header = accepted_token.map(|tok| format!("Bearer {tok}"));
            while let Ok((tcp, _)) = listener.accept().await {
                let expected = expected_header.clone();
                tokio::spawn(async move {
                    let callback =
                        |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
                            if req.uri().path() != "/ws" {
                                let mut err = ErrorResponse::new(None);
                                *err.status_mut() =
                                    tokio_tungstenite::tungstenite::http::StatusCode::NOT_FOUND;
                                return Err(err);
                            }
                            let auth = req
                                .headers()
                                .get("authorization")
                                .and_then(|v| v.to_str().ok());
                            if expected.as_deref().is_some_and(|want| auth == Some(want)) {
                                Ok(resp)
                            } else {
                                let mut err = ErrorResponse::new(None);
                                *err.status_mut() =
                                tokio_tungstenite::tungstenite::http::StatusCode::from_u16(
                                    reject_status,
                                )
                                .unwrap_or(
                                    tokio_tungstenite::tungstenite::http::StatusCode::UNAUTHORIZED,
                                );
                                Err(err)
                            }
                        };
                    if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(tcp, callback).await {
                        // Keep the accepted socket open until the client closes it.
                        while let Some(Ok(_)) = ws.next().await {}
                    }
                });
            }
        });
        addr
    });
    url::Url::parse(&format!("http://{addr}")).expect("server url")
}

fn settle(cx: &mut TestAppContext, app: &Entity<ConnApp>, done: impl Fn(&ConnApp) -> bool) {
    let deadline = Instant::now() + SETTLE;
    loop {
        cx.run_until_parked();
        if cx.read(|cx| done(app.read(cx))) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for app state");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_for(cx: &mut TestAppContext, duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

#[test]
fn is_auth_failure_matches_structured_rejection_and_legacy_strings() {
    assert!(is_auth_failure(None, AUTH_REJECTED_MESSAGE));
    assert!(is_auth_failure(None, "401 Unauthorized"));
    assert!(is_auth_failure(None, "token exchange failed with HTTP 401"));
    assert!(is_auth_failure(None, "auth failed"));
    assert!(is_auth_failure(None, "request unauthorized"));
    assert!(!is_auth_failure(
        None,
        "Another environment answers at this server's address."
    ));
    assert!(!is_auth_failure(None, "connection refused"));

    // Live connection with auth_rejected() == true matches regardless of message wording.
    let url = spawn_auth_ws_server(None, 401);
    let (conn, mut events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: url,
            credential: Credential::Bearer("stale".to_owned()),
        },
        RT.handle(),
        StartOptions {
            stop_on_auth_rejection: true,
            ..StartOptions::default()
        },
    );
    RT.block_on(async {
        loop {
            let ev = tokio::time::timeout(SETTLE, events.recv())
                .await
                .expect("status event")
                .expect("channel open");
            if matches!(ev, ClientEvent::Status(ConnectionStatus::Failed(_))) {
                break;
            }
        }
    });
    assert!(conn.auth_rejected());
    assert!(is_auth_failure(Some(&conn), "opaque failure text"));
    conn.close();
}

#[gpui_kit::test]
fn primary_auth_rejection_evicts_stale_bearer_and_repairs_once(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let env = "env-auth-primary-repair";
    let url = spawn_auth_ws_server(Some("fresh-primary-bearer"), 401);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![held_session_answer(env, &url, "fresh-primary-bearer")],
    ));
    let _installed = Installed::new(env, &gateway);

    let (_window, app) = mount_app(cx);
    // Intentionally leave self.orbit.fleet empty to also cover a 401 before fleet sync. A saved
    // bearer alone never opens a connection (`connect_orbit_target` asks the Hub first), so the
    // stale connection stands for a session the Hub confirmed earlier and the server has since
    // revoked: it may re-pair once.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.orbit.sessions.record_bearer(
                env.to_owned(),
                url.to_string(),
                "Primary Node".to_owned(),
                "stale-legacy-bearer".to_owned(),
            );
            app.connect_to_server_config(
                ServerConfig {
                    http_base_url: url.clone(),
                    credential: Credential::Bearer("stale-legacy-bearer".to_owned()),
                },
                Some(env.to_owned()),
                Some("Primary Node".to_owned()),
                true,
                cx,
            );
        });
    });

    settle(cx, &app, |app| {
        app.connected_for_test()
            && app.orbit.sessions.bearer_for(env) == Some("fresh-primary-bearer")
    });

    assert_eq!(
        gateway.seen_count(),
        1,
        "re-paired once through Orbit Gateway"
    );
    assert!(
        cx.read(|cx| app.read(cx).orbit.primary_can_repair_auth),
        "re-armed after reaching Connected"
    );
}

#[gpui_kit::test]
fn primary_auth_rejection_does_not_hot_loop_when_fresh_bearer_is_also_rejected(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let env = "env-auth-primary-no-loop";
    // Reject every bearer with 403 Forbidden (both stale and freshly paired).
    let url = spawn_auth_ws_server(None, 403);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![
            held_session_answer(env, &url, "still-rejected-1"),
            held_session_answer(env, &url, "still-rejected-2"),
            held_session_answer(env, &url, "still-rejected-3"),
        ],
    ));
    let _installed = Installed::new(env, &gateway);

    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env, &url)], None));
            app.orbit.sessions.record_bearer(
                env.to_owned(),
                url.to_string(),
                env.to_owned(),
                "stale-legacy-bearer".to_owned(),
            );
            app.connect_orbit_target(env.to_owned(), cx);
        });
    });

    // Waits until the one automatic re-pair ran, connected with the fresh bearer, got rejected,
    // and evicted that bearer too.
    settle(cx, &app, |app| {
        gateway.seen_count() == 1
            && app.orbit.sessions.bearer_for(env).is_none()
            && app.orbit.target_read.is_none()
            && matches!(
                app.status.as_ref(),
                Some(ConnectionStatus::Failed(msg)) if msg == AUTH_REJECTED_MESSAGE
            )
    });

    run_for(cx, Duration::from_millis(300));
    assert_eq!(
        gateway.seen_count(),
        1,
        "must not hot-loop when the freshly-paired bearer is also rejected"
    );
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .orbit
            .sessions
            .bearer_for(env)
            .map(str::to_owned)),
        None,
        "rejected bearer remains evicted"
    );
}

#[gpui_kit::test]
fn primary_legacy_401_string_still_evicts_bearer(cx: &mut TestAppContext) {
    let env = "env-auth-primary-legacy-str";
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.orbit.sessions.record_bearer(
                env.to_owned(),
                "http://127.0.0.1:9/".to_owned(),
                env.to_owned(),
                "stale-token".to_owned(),
            );
            app.apply_batch(
                vec![ClientEvent::Status(ConnectionStatus::Failed(
                    "401 Unauthorized".to_owned(),
                ))],
                Some(env),
                cx,
            );
        });
    });
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .orbit
            .sessions
            .bearer_for(env)
            .map(str::to_owned)),
        None
    );
}

#[gpui_kit::test]
fn linked_auth_rejection_evicts_stale_bearer_and_repairs_immediately(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let env = "env-auth-linked-repair";
    let url = spawn_auth_ws_server(Some("fresh-linked-bearer"), 401);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![held_session_answer(env, &url, "fresh-linked-bearer")],
    ));
    let _installed = Installed::new(env, &gateway);

    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env, &url)], None));
            app.orbit.sessions.record_linked_bearer(
                env.to_owned(),
                url.to_string(),
                env.to_owned(),
                "stale-linked-bearer".to_owned(),
            );
            app.connect_linked_for_test(
                env,
                ServerConfig {
                    http_base_url: url.clone(),
                    credential: Credential::Bearer("stale-linked-bearer".to_owned()),
                },
                cx,
            );
        });
    });

    // Without any fleet change event, the linked environment must evict the stale token, re-pair
    // via Orbit Gateway, and connect with the fresh token.
    settle(cx, &app, |app| {
        app.linked_connected_for_test(env)
            && app.orbit.sessions.bearer_for(env) == Some("fresh-linked-bearer")
    });

    assert_eq!(gateway.seen_count(), 1);
    assert_eq!(
        cx.read(|cx| app.read(cx).pair_failures_for_test(env)),
        None,
        "successful re-pair leaves no failure backoff"
    );
}

#[gpui_kit::test]
fn linked_auth_rejection_backs_off_when_freshly_paired_bearer_is_also_rejected(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let env = "env-auth-linked-backoff";
    let url = spawn_auth_ws_server(None, 401);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![
            held_session_answer(env, &url, "still-rejected-linked-1"),
            held_session_answer(env, &url, "still-rejected-linked-2"),
            held_session_answer(env, &url, "still-rejected-linked-3"),
        ],
    ));
    let _installed = Installed::new(env, &gateway);

    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env, &url)], None));
            app.orbit.sessions.record_linked_bearer(
                env.to_owned(),
                url.to_string(),
                env.to_owned(),
                "stale-linked-bearer".to_owned(),
            );
            app.connect_linked_for_test(
                env,
                ServerConfig {
                    http_base_url: url.clone(),
                    credential: Credential::Bearer("stale-linked-bearer".to_owned()),
                },
                cx,
            );
        });
    });

    // Stale bearer rejected -> immediately re-pairs once -> freshly-paired bearer rejected ->
    // disconnects, evicts bearer, and records PairFailure backoff without looping.
    settle(cx, &app, |app| {
        gateway.seen_count() == 1
            && app.pair_failures_for_test(env) == Some(1)
            && !app.pairing_for_test(env)
            && app.linked_generation_for_test(env).is_none()
            && app.orbit.sessions.bearer_for(env).is_none()
    });

    run_for(cx, Duration::from_millis(300));
    assert_eq!(
        gateway.seen_count(),
        1,
        "must not hot-loop after the freshly-paired linked bearer is rejected"
    );
    assert!(
        cx.read(|cx| app.read(cx).planned_pairings_for_test())
            .is_empty(),
        "planner holds the environment back during backoff"
    );
}

#[gpui_kit::test]
fn linked_legacy_401_and_auth_strings_still_evict_and_disconnect(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let silent = url::Url::parse("http://127.0.0.1:9/").expect("silent url");
    for (env, message) in [
        ("env-legacy-401", "401 Unauthorized"),
        ("env-legacy-auth", "auth failed"),
        ("env-structured-msg", AUTH_REJECTED_MESSAGE),
    ] {
        let (_window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env, &silent)], None));
                app.orbit.sessions.record_linked_bearer(
                    env.to_owned(),
                    silent.to_string(),
                    env.to_owned(),
                    "stale-token".to_owned(),
                );
                app.connect_linked_for_test(
                    env,
                    ServerConfig {
                        http_base_url: silent.clone(),
                        credential: Credential::Bearer("stale-token".to_owned()),
                    },
                    cx,
                );
            });
        });
        let generation = cx
            .read(|cx| app.read(cx).linked_generation_for_test(env))
            .expect("linked connection held");
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.apply_linked_batch(
                    vec![conn_client::environments::EnvironmentEvent {
                        environment_id: env.to_owned(),
                        generation,
                        event: ClientEvent::Status(ConnectionStatus::Failed(message.to_owned())),
                    }],
                    cx,
                );
            });
        });
        assert_eq!(
            cx.read(|cx| app
                .read(cx)
                .orbit
                .sessions
                .bearer_for(env)
                .map(str::to_owned)),
            None,
            "{message}: stale bearer evicted"
        );
        assert_eq!(
            cx.read(|cx| app.read(cx).linked_generation_for_test(env)),
            None,
            "{message}: rejected connection disconnected"
        );
        assert_eq!(
            cx.read(|cx| app.read(cx).planned_pairings_for_test()),
            vec![env.to_owned()],
            "{message}: planner immediately wants to pair again"
        );
    }
}
