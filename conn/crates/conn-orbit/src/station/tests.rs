//! Synthetic tests for authenticated Station insight reads (`GET /api/v1/status`,
//! `GET /api/v1/activity`, `GET /api/v1/providers`).
//!
//! Uses only synthetic credentials, a scripted `GatewayTransport`, and ephemeral loopback TCP
//! servers bound to `127.0.0.1:0`. Never contacts a real Station or Gateway.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;
use crate::fleet::OrbitFleetClient;
use crate::gateway::{BoxFuture, GatewayRequest, GatewayResponse, checked_url};

const CANARY: &str = "canary-SECRET-station-9f8e7d";
const ENV_ALPHA: &str = "env-alpha";
const ENV_BETA: &str = "env-beta";
const TOKEN_ALPHA: &str = "synth-bearer-alpha-01";
const TOKEN_BETA: &str = "synth-bearer-beta-02";
const TOKEN_REFRESHED: &str = "synth-bearer-alpha-refreshed-03";
const OP_UUID: &str = "00000000-0000-4000-8000-000000000042";

#[derive(Debug, Clone)]
struct RecordedStationRequest {
    method: String,
    path: String,
    authorization: Option<String>,
    accept: Option<String>,
    origin: Option<String>,
}

#[derive(Clone)]
struct MockHttpReply {
    status: u16,
    reason: &'static str,
    headers: Vec<(String, String)>,
    body: String,
    stall: bool,
}

impl MockHttpReply {
    fn json(status: u16, body: &Value) -> Self {
        Self {
            status,
            reason: reason_phrase(status),
            headers: vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("cache-control".to_owned(), "no-store".to_owned()),
            ],
            body: body.to_string(),
            stall: false,
        }
    }

    fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason_phrase(status),
            headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
            body: body.into(),
            stall: false,
        }
    }

    fn redirect(status: u16, location: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason_phrase(status),
            headers: vec![
                ("location".to_owned(), location.into()),
                ("content-type".to_owned(), "text/plain".to_owned()),
            ],
            body: body.into(),
            stall: false,
        }
    }

    fn stall() -> Self {
        Self {
            status: 200,
            reason: "OK",
            headers: Vec::new(),
            body: String::new(),
            stall: true,
        }
    }
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

struct MockStation {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<RecordedStationRequest>>>,
    task: JoinHandle<()>,
}

impl MockStation {
    async fn start<F>(handler: F) -> Self
    where
        F: Fn(&RecordedStationRequest) -> MockHttpReply + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback mock station");
        let addr = listener.local_addr().expect("mock station local_addr");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_req = Arc::clone(&seen_clone);
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    let reply = handler(&req);
                    seen_req.lock().expect("seen lock").push(req);
                    if reply.stall {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        return;
                    }
                    let mut raw = format!(
                        "HTTP/1.1 {} {}\r\ncontent-length: {}\r\nconnection: close\r\n",
                        reply.status,
                        reply.reason,
                        reply.body.len()
                    );
                    for (name, value) in &reply.headers {
                        raw.push_str(&format!("{name}: {value}\r\n"));
                    }
                    raw.push_str("\r\n");
                    raw.push_str(&reply.body);
                    let _ = stream.write_all(raw.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        Self { addr, seen, task }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<RecordedStationRequest> {
        self.seen.lock().expect("seen lock").clone()
    }
}

impl Drop for MockStation {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<RecordedStationRequest> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 16_384 {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut authorization = None;
    let mut accept = None;
    let mut origin = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let trimmed = value.trim().to_owned();
            if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(trimmed);
            } else if name.eq_ignore_ascii_case("accept") {
                accept = Some(trimmed);
            } else if name.eq_ignore_ascii_case("origin") {
                origin = Some(trimmed);
            }
        }
    }
    Some(RecordedStationRequest {
        method,
        path,
        authorization,
        accept,
        origin,
    })
}

struct ScriptedGateway {
    seen: Mutex<Vec<GatewayRequest>>,
    handler: Mutex<Box<dyn FnMut(&GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send>>,
}

impl ScriptedGateway {
    fn new(
        handler: impl FnMut(&GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            handler: Mutex::new(Box::new(handler)),
        })
    }

    fn queue(replies: Vec<Result<GatewayResponse, GatewayError>>) -> Arc<Self> {
        let mut queue = VecDeque::from(replies);
        Self::new(move |_| queue.pop_front().expect("unexpected extra Gateway request"))
    }

    fn seen(&self) -> Vec<GatewayRequest> {
        self.seen.lock().expect("gateway seen").clone()
    }
}

impl GatewayTransport for ScriptedGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        assert!(
            checked_url(&request).is_ok(),
            "Gateway request must pass allowlist: {request:?}"
        );
        self.seen
            .lock()
            .expect("gateway seen")
            .push(request.clone());
        let reply = (self.handler.lock().expect("gateway handler"))(&request);
        Box::pin(async move { reply })
    }
}

fn held_reply(
    env_id: &str,
    url: &str,
    token: &str,
    expires_at: Value,
) -> Result<GatewayResponse, GatewayError> {
    Ok(GatewayResponse {
        status: 200,
        body: json!({
            "data": {
                "environment_id": env_id,
                "url": url,
                "token_type": "Bearer",
                "access_token": token,
                "expires_at": expires_at,
            }
        })
        .to_string(),
    })
}

fn gateway_error_reply(
    status: u16,
    code: &str,
    message: &str,
) -> Result<GatewayResponse, GatewayError> {
    Ok(GatewayResponse {
        status,
        body: json!({ "error": { "code": code, "message": message } }).to_string(),
    })
}

fn assert_sanitized(err: &StationInsightError, forbidden: &[&str]) {
    let display = format!("{err}");
    let debug = format!("{err:?}");
    for needle in forbidden {
        assert!(
            !display.contains(needle),
            "Display leaked forbidden text `{needle}`: {display}"
        );
        assert!(
            !debug.contains(needle),
            "Debug leaked forbidden text `{needle}`: {debug}"
        );
    }
}

#[tokio::test]
async fn reads_all_three_endpoints_across_two_distinct_environments_independently() {
    let station_alpha = MockStation::start(|req| {
        if req.authorization.as_deref() != Some("Bearer synth-bearer-alpha-01") {
            return MockHttpReply::raw(401, "wrong token");
        }
        match req.path.as_str() {
            "/api/v1/status" => MockHttpReply::json(
                200,
                &json!({
                    "status": "ok",
                    "version": "0.7.2",
                    "uptimeSeconds": 120,
                    "startedAt": "2026-12-14T14:00:00.000Z",
                    "environmentId": ENV_ALPHA,
                }),
            ),
            "/api/v1/activity" => MockHttpReply::json(
                200,
                &json!({
                    "activeThreads": 2,
                    "runningTurns": 1,
                    "queuedWork": 3,
                    "activeSessions": 4,
                }),
            ),
            "/api/v1/providers" => MockHttpReply::json(
                200,
                &json!({
                    "providers": [
                        {
                            "driver": "codex",
                            "instanceId": "codex",
                            "availability": "available",
                            "installedVersion": "0.177.1",
                            "authStatus": "authenticated",
                        },
                        {
                            "driver": "claudeAgent",
                            "instanceId": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                            "availability": "unknown",
                            "installedVersion": null,
                            "authStatus": "unknown",
                        },
                        {
                            "driver": "grok",
                            "instanceId": "grok",
                            "availability": "unavailable",
                            "installedVersion": "1.2.3-rc.1",
                            "authStatus": "unauthenticated",
                        }
                    ]
                }),
            ),
            _ => MockHttpReply::raw(404, "not found"),
        }
    })
    .await;

    let station_beta = MockStation::start(|req| {
        if req.authorization.as_deref() != Some("Bearer synth-bearer-beta-02") {
            return MockHttpReply::raw(401, "wrong token");
        }
        match req.path.as_str() {
            "/api/v1/status" => MockHttpReply::json(
                200,
                &json!({
                    "status": "ok",
                    "version": "0.7.3-beta.1",
                    "uptimeSeconds": 0,
                    "startedAt": "2026-12-14T15:00:00Z",
                    "environmentId": ENV_BETA,
                }),
            ),
            "/api/v1/activity" => MockHttpReply::json(
                200,
                &json!({
                    "activeThreads": 0,
                    "runningTurns": 0,
                    "queuedWork": 0,
                    "activeSessions": 0,
                }),
            ),
            "/api/v1/providers" => MockHttpReply::json(200, &json!({ "providers": [] })),
            _ => MockHttpReply::raw(404, "not found"),
        }
    })
    .await;

    let alpha_url = station_alpha.base_url();
    let beta_url = station_beta.base_url();
    let gateway = ScriptedGateway::new(move |req| match req.path.as_str() {
        "/environments/env-alpha/session" => {
            held_reply(ENV_ALPHA, &alpha_url, TOKEN_ALPHA, Value::Null)
        }
        "/environments/env-beta/session" => {
            held_reply(ENV_BETA, &beta_url, TOKEN_BETA, Value::Null)
        }
        other => panic!("unexpected Gateway path: {other}"),
    });

    let client = OrbitFleetClient::new(Arc::clone(&gateway) as Arc<dyn GatewayTransport>);

    let (status_a, status_b, activity_a, activity_b, providers_a, providers_b) = tokio::join!(
        client.station_status(ENV_ALPHA),
        client.station_status(ENV_BETA),
        client.station_activity(ENV_ALPHA),
        client.station_activity(ENV_BETA),
        client.station_providers(ENV_ALPHA),
        client.station_providers(ENV_BETA),
    );

    assert_eq!(
        status_a.expect("alpha status"),
        StationStatus {
            status: StationHealthStatus::Ok,
            version: "0.7.2".to_owned(),
            uptime_seconds: 120,
            started_at: "2026-12-14T14:00:00.000Z".to_owned(),
            environment_id: ENV_ALPHA.to_owned(),
        },
        "alpha status must match Station A"
    );
    assert_eq!(
        status_b.expect("beta status"),
        StationStatus {
            status: StationHealthStatus::Ok,
            version: "0.7.3-beta.1".to_owned(),
            uptime_seconds: 0,
            started_at: "2026-12-14T15:00:00Z".to_owned(),
            environment_id: ENV_BETA.to_owned(),
        },
        "beta status must match Station B"
    );

    let activity_a = activity_a.expect("alpha activity");
    assert_eq!(
        activity_a,
        StationActivity {
            active_threads: 2,
            running_turns: 1,
            queued_work: 3,
            active_sessions: 4,
        },
        "alpha activity counts"
    );
    assert!(!activity_a.is_idle(), "alpha has active work");

    let activity_b = activity_b.expect("beta activity");
    assert_eq!(
        activity_b,
        StationActivity {
            active_threads: 0,
            running_turns: 0,
            queued_work: 0,
            active_sessions: 0,
        },
        "beta reports true zero activity"
    );
    assert!(activity_b.is_idle(), "beta true zero activity is idle");

    assert_eq!(
        providers_a.expect("alpha providers"),
        StationProviders {
            providers: vec![
                StationProvider {
                    driver: "codex".to_owned(),
                    instance_id: "codex".to_owned(),
                    availability: StationProviderAvailability::Available,
                    installed_version: Some("0.177.1".to_owned()),
                    auth_status: StationProviderAuthStatus::Authenticated,
                },
                StationProvider {
                    driver: "claudeAgent".to_owned(),
                    instance_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                        .to_owned(),
                    availability: StationProviderAvailability::Unknown,
                    installed_version: None,
                    auth_status: StationProviderAuthStatus::Unknown,
                },
                StationProvider {
                    driver: "grok".to_owned(),
                    instance_id: "grok".to_owned(),
                    availability: StationProviderAvailability::Unavailable,
                    installed_version: Some("1.2.3-rc.1".to_owned()),
                    auth_status: StationProviderAuthStatus::Unauthenticated,
                },
            ],
        },
        "alpha provider inventory"
    );
    assert_eq!(
        providers_b.expect("beta providers"),
        StationProviders {
            providers: Vec::new()
        },
        "beta empty provider inventory"
    );

    for (label, seen, expected_auth) in [
        (
            "alpha",
            station_alpha.seen(),
            format!("Bearer {TOKEN_ALPHA}"),
        ),
        ("beta", station_beta.seen(), format!("Bearer {TOKEN_BETA}")),
    ] {
        assert_eq!(seen.len(), 3, "{label} received exactly 3 insight reads");
        for req in &seen {
            assert_eq!(req.method, "GET", "{label} method must be GET");
            assert_eq!(
                req.authorization.as_deref(),
                Some(expected_auth.as_str()),
                "{label} must receive only its own bearer"
            );
            assert_eq!(
                req.accept.as_deref(),
                Some("application/json"),
                "{label} must request JSON"
            );
            assert_eq!(req.origin, None, "{label} must never send Origin");
            assert!(
                matches!(
                    req.path.as_str(),
                    "/api/v1/status" | "/api/v1/activity" | "/api/v1/providers"
                ),
                "{label} hit unexpected path {}",
                req.path
            );
        }
    }

    assert!(
        gateway.seen().iter().all(|req| !req.path.contains("wake")),
        "insight reads must never wake an Instance"
    );
}

#[tokio::test]
async fn unknown_wire_fields_are_dropped_and_never_surface() {
    let station = MockStation::start(|req| match req.path.as_str() {
        "/api/v1/status" => MockHttpReply::json(
            200,
            &json!({
                "status": "ok",
                "version": "0.7.2",
                "uptimeSeconds": 10,
                "startedAt": "2026-12-14T14:00:00Z",
                "environmentId": ENV_ALPHA,
                "extraSecret": CANARY,
                "nestedMeta": { "email": CANARY }
            }),
        ),
        "/api/v1/activity" => MockHttpReply::json(
            200,
            &json!({
                "activeThreads": 0,
                "runningTurns": 0,
                "queuedWork": 0,
                "activeSessions": 0,
                "threadTitles": [CANARY]
            }),
        ),
        "/api/v1/providers" => MockHttpReply::json(
            200,
            &json!({
                "extraTop": CANARY,
                "providers": [{
                    "driver": "codex",
                    "instanceId": "codex",
                    "availability": "available",
                    "installedVersion": "0.177.1",
                    "authStatus": "authenticated",
                    "apiKey": CANARY,
                    "email": CANARY,
                    "runtimePaths": { "binary": CANARY }
                }]
            }),
        ),
        _ => MockHttpReply::raw(404, "not found"),
    })
    .await;

    let url = station.base_url();
    let gateway =
        ScriptedGateway::new(move |_| held_reply(ENV_ALPHA, &url, TOKEN_ALPHA, Value::Null));
    let client = OrbitFleetClient::new(gateway);

    let status = client.station_status(ENV_ALPHA).await.expect("status");
    let activity = client.station_activity(ENV_ALPHA).await.expect("activity");
    let providers = client
        .station_providers(ENV_ALPHA)
        .await
        .expect("providers");

    for serialized in [
        format!("{status:?}"),
        serde_json::to_string(&status).expect("status json"),
        format!("{activity:?}"),
        serde_json::to_string(&activity).expect("activity json"),
        format!("{providers:?}"),
        serde_json::to_string(&providers).expect("providers json"),
    ] {
        assert!(
            !serialized.contains(CANARY),
            "unknown wire metadata leaked into typed output: {serialized}"
        );
    }
}

#[tokio::test]
async fn wrong_target_and_wrong_environment_responses_are_rejected() {
    let station_beta = MockStation::start(|_| {
        MockHttpReply::json(
            200,
            &json!({
                "status": "ok",
                "version": "0.7.2",
                "uptimeSeconds": 5,
                "startedAt": "2026-12-14T14:00:00Z",
                "environmentId": ENV_BETA,
            }),
        )
    })
    .await;

    // 1. Gateway returns held session for env-beta when env-alpha was requested.
    let url_b = station_beta.base_url();
    let gateway =
        ScriptedGateway::queue(vec![held_reply(ENV_BETA, &url_b, TOKEN_BETA, Value::Null)]);
    let client = OrbitFleetClient::new(Arc::clone(&gateway) as Arc<dyn GatewayTransport>);
    assert_eq!(
        client.station_status(ENV_ALPHA).await,
        Err(StationInsightError::WrongEnvironment {
            endpoint: StationInsightEndpoint::Status
        }),
        "mismatched held session environment_id must be rejected"
    );
    assert!(
        station_beta.seen().is_empty(),
        "Station B must receive zero requests when held session mismatches"
    );

    // 2. Gateway 202 hold Operation names a different instance_id than requested.
    let gateway_wrong_instance = ScriptedGateway::queue(vec![Ok(GatewayResponse {
        status: 202,
        body: json!({
            "data": {
                "id": OP_UUID,
                "node": "beast",
                "kind": "conn.session_hold",
                "input": { "held_id": 1, "instance_id": 999, "consumer": "desktop" },
                "status": "running",
                "result": null,
                "error": null,
                "error_code": null,
                "created_at": "2026-12-14T14:00:00+00:00",
                "finished_at": null,
                "poll_after_seconds": 2
            }
        })
        .to_string(),
    })]);
    let client_wrong_inst = OrbitFleetClient::new(gateway_wrong_instance);
    let req = HeldSessionRequest::new(ENV_ALPHA).with_instance_id(Some(42));
    assert_eq!(
        client_wrong_inst.station_activity_for(&req).await,
        Err(StationInsightError::WrongEnvironment {
            endpoint: StationInsightEndpoint::Activity
        }),
        "hold Operation with wrong instance_id must be rejected"
    );

    // 3. Held session matches env-alpha, but Station /api/v1/status claims env-beta.
    let gateway_lying_station = ScriptedGateway::queue(vec![held_reply(
        ENV_ALPHA,
        &url_b,
        TOKEN_ALPHA,
        Value::Null,
    )]);
    let client_lying = OrbitFleetClient::new(gateway_lying_station);
    assert_eq!(
        client_lying.station_status(ENV_ALPHA).await,
        Err(StationInsightError::WrongEnvironment {
            endpoint: StationInsightEndpoint::Status
        }),
        "Station /api/v1/status returning a different environmentId must be rejected"
    );

    // 4. Invalid / unsafe environment_ids are rejected before any Gateway or Station call.
    let never_gateway = ScriptedGateway::new(|req| panic!("must not send Gateway call: {req:?}"));
    let client_invalid =
        OrbitFleetClient::new(Arc::clone(&never_gateway) as Arc<dyn GatewayTransport>);
    for bad_id in [
        "",
        "../env-beta",
        "env-alpha?x=1",
        "env alpha",
        "env%2fbeta",
        "env/beta",
    ] {
        assert_eq!(
            client_invalid.station_status(bad_id).await,
            Err(StationInsightError::InvalidTarget {
                endpoint: StationInsightEndpoint::Status
            }),
            "bad environment_id `{bad_id}` must be rejected"
        );
    }
    assert!(
        never_gateway.seen().is_empty(),
        "invalid targets must not reach Gateway"
    );
}

#[tokio::test]
async fn auth_denial_revocation_expired_session_and_bounded_401_refresh() {
    let empty_station = MockStation::start(|_| panic!("Station must not be contacted")).await;
    let empty_url = empty_station.base_url();

    // 1. Gateway 403 denials.
    for code in ["node_access.required", "peer.identity_unknown"] {
        let gateway = ScriptedGateway::queue(vec![gateway_error_reply(403, code, CANARY)]);
        let client = OrbitFleetClient::new(gateway);
        let err = client
            .station_activity(ENV_ALPHA)
            .await
            .expect_err("gateway 403 must deny");
        assert_eq!(
            err,
            StationInsightError::AuthDenied {
                endpoint: StationInsightEndpoint::Activity,
                status: 403,
                code: Some(code.to_owned()),
            },
            "gateway 403 {code} maps to AuthDenied"
        );
        assert!(err.is_auth_denied(), "is_auth_denied must be true");
        assert_sanitized(&err, &[CANARY]);
    }

    // 2. Gateway 401 (undocumented in held-session contract -> HoldError::UnexpectedStatus)
    // must map to AuthDenied (401), never InvalidResponse.
    let gateway_401 = ScriptedGateway::queue(vec![Ok(GatewayResponse {
        status: 401,
        body: format!("unauthorized {CANARY}"),
    })]);
    let client_401 = OrbitFleetClient::new(gateway_401);
    let err = client_401
        .station_status(ENV_ALPHA)
        .await
        .expect_err("gateway 401 must deny");
    assert_eq!(
        err,
        StationInsightError::AuthDenied {
            endpoint: StationInsightEndpoint::Status,
            status: 401,
            code: None,
        },
        "gateway 401 must map to AuthDenied"
    );
    assert!(err.is_auth_denied(), "gateway 401 is auth denied");
    assert_sanitized(&err, &[CANARY]);

    // 3. Expired held session (Gateway returned HTTP 200 with past expires_at):
    // must be SessionExpired with status() == None, NEVER AuthDenied with HTTP 200.
    let gateway_expired = ScriptedGateway::queue(vec![held_reply(
        ENV_ALPHA,
        &empty_url,
        TOKEN_ALPHA,
        json!("2020-01-01T00:00:00Z"),
    )]);
    let client_expired = OrbitFleetClient::new(gateway_expired);
    let err = client_expired
        .station_providers(ENV_ALPHA)
        .await
        .expect_err("expired session must fail");
    assert_eq!(
        err,
        StationInsightError::SessionExpired {
            endpoint: StationInsightEndpoint::Providers,
        },
        "expired held session must map to SessionExpired"
    );
    assert!(err.is_session_expired(), "is_session_expired must be true");
    assert!(
        !err.is_auth_denied(),
        "local expiry must not report HTTP auth denial"
    );
    assert_eq!(err.status(), None, "local expiry must never carry HTTP 200");
    assert!(
        !format!("{err}").contains("200"),
        "Display must never report HTTP 200 for expired session"
    );
    assert!(
        empty_station.seen().is_empty(),
        "Station must not be contacted with an expired session"
    );

    // 4. Station 403 (missing orchestration:read) -> AuthDenied without retry.
    let station_403 = MockStation::start(|_| {
        MockHttpReply::json(
            403,
            &json!({
                "_tag": "EnvironmentScopeRequiredError",
                "code": "insufficient_scope",
                "requiredPermission": "orchestration:read",
                "secret": CANARY
            }),
        )
    })
    .await;
    let url_403 = station_403.base_url();
    let gateway_403 = ScriptedGateway::queue(vec![held_reply(
        ENV_ALPHA,
        &url_403,
        TOKEN_ALPHA,
        Value::Null,
    )]);
    let client_403 = OrbitFleetClient::new(Arc::clone(&gateway_403) as Arc<dyn GatewayTransport>);
    let err = client_403
        .station_activity(ENV_ALPHA)
        .await
        .expect_err("station 403 must deny");
    assert_eq!(
        err,
        StationInsightError::AuthDenied {
            endpoint: StationInsightEndpoint::Activity,
            status: 403,
            code: None,
        },
        "station 403 maps to AuthDenied"
    );
    assert_eq!(
        gateway_403.seen().len(),
        1,
        "station 403 must not refresh session"
    );
    assert_eq!(station_403.seen().len(), 1, "station 403 must not retry");
    assert_sanitized(&err, &[CANARY, TOKEN_ALPHA, &url_403]);

    // 5. Station 401 once, then succeeds after single bounded held-session refresh.
    let station_refresh = MockStation::start(|req| {
        if req.authorization.as_deref() == Some("Bearer synth-bearer-alpha-refreshed-03") {
            MockHttpReply::json(
                200,
                &json!({
                    "activeThreads": 1,
                    "runningTurns": 1,
                    "queuedWork": 0,
                    "activeSessions": 1,
                }),
            )
        } else {
            MockHttpReply::raw(401, format!("expired {CANARY}"))
        }
    })
    .await;
    let url_refresh = station_refresh.base_url();
    let gateway_refresh = ScriptedGateway::queue(vec![
        held_reply(ENV_ALPHA, &url_refresh, TOKEN_ALPHA, Value::Null),
        held_reply(ENV_ALPHA, &url_refresh, TOKEN_REFRESHED, Value::Null),
    ]);
    let client_refresh =
        OrbitFleetClient::new(Arc::clone(&gateway_refresh) as Arc<dyn GatewayTransport>);
    let activity = client_refresh
        .station_activity(ENV_ALPHA)
        .await
        .expect("single 401 refresh must succeed");
    assert_eq!(
        activity.running_turns, 1,
        "refreshed call returned typed payload"
    );
    assert_eq!(
        gateway_refresh.seen().len(),
        2,
        "exactly 1 refresh after 401"
    );
    let seen = station_refresh.seen();
    assert_eq!(seen.len(), 2, "Station called twice (stale then refreshed)");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer synth-bearer-alpha-01"),
        "first attempt used initial bearer"
    );
    assert_eq!(
        seen[1].authorization.as_deref(),
        Some("Bearer synth-bearer-alpha-refreshed-03"),
        "second attempt used refreshed bearer"
    );

    // 6. Station 401 twice (revoked) -> bounded to 1 refresh, then AuthDenied(401).
    let station_revoked = MockStation::start(|_| MockHttpReply::raw(401, CANARY)).await;
    let url_revoked = station_revoked.base_url();
    let gateway_revoked = ScriptedGateway::queue(vec![
        held_reply(ENV_ALPHA, &url_revoked, TOKEN_ALPHA, Value::Null),
        held_reply(ENV_ALPHA, &url_revoked, TOKEN_REFRESHED, Value::Null),
    ]);
    let client_revoked =
        OrbitFleetClient::new(Arc::clone(&gateway_revoked) as Arc<dyn GatewayTransport>);
    let err = client_revoked
        .station_status(ENV_ALPHA)
        .await
        .expect_err("persistent 401 must fail");
    assert_eq!(
        err,
        StationInsightError::AuthDenied {
            endpoint: StationInsightEndpoint::Status,
            status: 401,
            code: None,
        },
        "persistent 401 maps to AuthDenied"
    );
    assert_eq!(
        gateway_revoked.seen().len(),
        2,
        "refresh is bounded to 1 retry"
    );
    assert_eq!(
        station_revoked.seen().len(),
        2,
        "Station calls bounded to 2"
    );
    assert_sanitized(&err, &[CANARY, TOKEN_ALPHA, TOKEN_REFRESHED, &url_revoked]);

    // 7. Station 401 on attempt 1, then Gateway denies refresh with 403.
    let gateway_revoked_mid = ScriptedGateway::queue(vec![
        held_reply(ENV_ALPHA, &url_revoked, TOKEN_ALPHA, Value::Null),
        gateway_error_reply(403, "node_access.required", CANARY),
    ]);
    let client_revoked_mid =
        OrbitFleetClient::new(Arc::clone(&gateway_revoked_mid) as Arc<dyn GatewayTransport>);
    let err = client_revoked_mid
        .station_providers(ENV_ALPHA)
        .await
        .expect_err("revoked access during refresh must deny");
    assert_eq!(
        err,
        StationInsightError::AuthDenied {
            endpoint: StationInsightEndpoint::Providers,
            status: 403,
            code: Some("node_access.required".to_owned()),
        },
        "mid-refresh Gateway denial propagates as AuthDenied"
    );
    assert_eq!(
        gateway_revoked_mid.seen().len(),
        2,
        "initial + denied refresh"
    );
    assert_sanitized(&err, &[CANARY]);
}

#[tokio::test]
async fn missing_older_endpoints_and_unavailable_are_distinct_from_zero_activity() {
    // 1. Older Station answering 404 on all three endpoints -> Unsupported(404), no retry, never zero.
    let older_station =
        MockStation::start(|_| MockHttpReply::raw(404, format!("not found {CANARY}"))).await;
    let older_url = older_station.base_url();
    let gateway_404 =
        ScriptedGateway::new(move |_| held_reply(ENV_ALPHA, &older_url, TOKEN_ALPHA, Value::Null));
    let client_404 = OrbitFleetClient::new(Arc::clone(&gateway_404) as Arc<dyn GatewayTransport>);

    let err_status = client_404
        .station_status(ENV_ALPHA)
        .await
        .expect_err("404 status must be Unsupported");
    let err_activity = client_404
        .station_activity(ENV_ALPHA)
        .await
        .expect_err("404 activity must be Unsupported, never zero");
    let err_providers = client_404
        .station_providers(ENV_ALPHA)
        .await
        .expect_err("404 providers must be Unsupported, never empty");

    assert_eq!(
        err_status,
        StationInsightError::Unsupported {
            endpoint: StationInsightEndpoint::Status,
            status: 404,
        },
        "404 status"
    );
    assert_eq!(
        err_activity,
        StationInsightError::Unsupported {
            endpoint: StationInsightEndpoint::Activity,
            status: 404,
        },
        "404 activity"
    );
    assert_eq!(
        err_providers,
        StationInsightError::Unsupported {
            endpoint: StationInsightEndpoint::Providers,
            status: 404,
        },
        "404 providers"
    );
    assert!(err_activity.is_unsupported(), "is_unsupported true for 404");
    assert!(!err_activity.is_auth_denied(), "404 is not auth denial");
    assert!(
        !err_activity.is_unavailable(),
        "404 is Unsupported, not generic Unavailable"
    );
    assert_eq!(older_station.seen().len(), 3, "no retries on 404");
    assert_sanitized(&err_activity, &[CANARY, TOKEN_ALPHA]);

    // 2. Station 405 and 501 -> Unsupported; Station 503 (missing engine) and 500 -> Unavailable.
    for (status, expect_unsupported) in [(405, true), (501, true), (503, false), (500, false)] {
        let station = MockStation::start(move |_| MockHttpReply::raw(status, CANARY)).await;
        let url = station.base_url();
        let gateway =
            ScriptedGateway::queue(vec![held_reply(ENV_ALPHA, &url, TOKEN_ALPHA, Value::Null)]);
        let client = OrbitFleetClient::new(gateway);
        let err = client
            .station_activity(ENV_ALPHA)
            .await
            .expect_err("non-200 must fail");
        if expect_unsupported {
            assert_eq!(
                err,
                StationInsightError::Unsupported {
                    endpoint: StationInsightEndpoint::Activity,
                    status,
                },
                "Station {status} maps to Unsupported"
            );
        } else {
            assert_eq!(
                err,
                StationInsightError::Unavailable {
                    endpoint: StationInsightEndpoint::Activity,
                    status: Some(status),
                    code: None,
                },
                "Station {status} maps to Unavailable, never zero"
            );
        }
        assert_sanitized(&err, &[CANARY, &url]);
    }

    // 3. Gateway 429, 503, 500, 504 (undocumented statuses -> HoldError::UnexpectedStatus)
    // must map to Unavailable (never InvalidResponse); Gateway 408 maps to TimedOut.
    for status in [429_u16, 503, 500, 504] {
        let gateway = ScriptedGateway::queue(vec![Ok(GatewayResponse {
            status,
            body: format!("gateway busy {CANARY}"),
        })]);
        let client = OrbitFleetClient::new(gateway);
        let err = client
            .station_activity(ENV_ALPHA)
            .await
            .expect_err("gateway transient failure must be Unavailable");
        assert_eq!(
            err,
            StationInsightError::Unavailable {
                endpoint: StationInsightEndpoint::Activity,
                status: Some(status),
                code: None,
            },
            "Gateway {status} must map to Unavailable"
        );
        assert!(err.is_unavailable(), "Gateway {status} is unavailable");
        assert_sanitized(&err, &[CANARY]);
    }

    let gateway_408 = ScriptedGateway::queue(vec![Ok(GatewayResponse {
        status: 408,
        body: CANARY.to_owned(),
    })]);
    let client_408 = OrbitFleetClient::new(gateway_408);
    assert_eq!(
        client_408.station_status(ENV_ALPHA).await,
        Err(StationInsightError::TimedOut {
            endpoint: StationInsightEndpoint::Status,
        }),
        "Gateway 408 must map to TimedOut"
    );

    // 4. Gateway asleep Instance (`conn.environment_asleep` failed hold Operation):
    // must map to Unavailable with status: None (never HTTP 200), and must NOT wake.
    let gateway_asleep = ScriptedGateway::queue(vec![Ok(GatewayResponse {
        status: 202,
        body: json!({
            "data": {
                "id": OP_UUID,
                "node": "beast",
                "kind": "conn.session_hold",
                "input": { "held_id": 2, "instance_id": 1, "consumer": "desktop" },
                "status": "failed",
                "result": null,
                "error": format!("asleep {CANARY}"),
                "error_code": "conn.environment_asleep",
                "created_at": "2026-12-14T14:00:00+00:00",
                "finished_at": "2026-12-14T14:00:01+00:00",
                "poll_after_seconds": null
            }
        })
        .to_string(),
    })]);
    let client_asleep =
        OrbitFleetClient::new(Arc::clone(&gateway_asleep) as Arc<dyn GatewayTransport>);
    let err = client_asleep
        .station_activity(ENV_ALPHA)
        .await
        .expect_err("asleep environment must be Unavailable");
    assert_eq!(
        err,
        StationInsightError::Unavailable {
            endpoint: StationInsightEndpoint::Activity,
            status: None,
            code: Some("conn.environment_asleep".to_owned()),
        },
        "asleep environment maps to Unavailable with no bogus HTTP 200 status"
    );
    assert!(
        gateway_asleep
            .seen()
            .iter()
            .all(|req| !req.path.contains("wake")),
        "asleep environment must never trigger wake"
    );
    assert_sanitized(&err, &[CANARY]);

    // 5. Gateway 404 (environment not found) and 409 conflicts map to Unavailable, distinct from
    // Station Unsupported(404).
    for (status, code) in [
        (404_u16, "not_found"),
        (409, "conn.environment_unavailable"),
        (409, "conn.admin_session_expired"),
    ] {
        let gateway = ScriptedGateway::queue(vec![gateway_error_reply(status, code, CANARY)]);
        let client = OrbitFleetClient::new(gateway);
        let err = client
            .station_activity(ENV_ALPHA)
            .await
            .expect_err("gateway error must fail");
        assert_eq!(
            err,
            StationInsightError::Unavailable {
                endpoint: StationInsightEndpoint::Activity,
                status: Some(status),
                code: Some(code.to_owned()),
            },
            "Gateway {status} {code} maps to Unavailable"
        );
        assert_sanitized(&err, &[CANARY]);
    }

    // 6. Station 200 with missing activity fields `{}` must be InvalidResponse, never zero.
    let partial_station = MockStation::start(|_| MockHttpReply::json(200, &json!({}))).await;
    let partial_url = partial_station.base_url();
    let gateway_partial = ScriptedGateway::queue(vec![held_reply(
        ENV_ALPHA,
        &partial_url,
        TOKEN_ALPHA,
        Value::Null,
    )]);
    let client_partial = OrbitFleetClient::new(gateway_partial);
    assert_eq!(
        client_partial.station_activity(ENV_ALPHA).await,
        Err(StationInsightError::InvalidResponse {
            endpoint: StationInsightEndpoint::Activity,
            status: Some(200),
        }),
        "missing activity fields must fail decoding, never default to zero"
    );
}

#[tokio::test]
async fn redirect_responses_are_isolated_and_never_followed() {
    let trap = MockStation::start(|_| MockHttpReply::json(200, &json!({}))).await;
    let trap_location = format!("{}/steal?token={CANARY}", trap.base_url());

    for status in [301_u16, 302, 303, 307, 308] {
        let loc = trap_location.clone();
        let station =
            MockStation::start(move |_| MockHttpReply::redirect(status, loc.clone(), CANARY)).await;
        let station_url = station.base_url();
        let gateway = ScriptedGateway::queue(vec![held_reply(
            ENV_ALPHA,
            &station_url,
            TOKEN_ALPHA,
            Value::Null,
        )]);
        let client = OrbitFleetClient::new(gateway);
        let err = client
            .station_status(ENV_ALPHA)
            .await
            .expect_err("redirect must be rejected");
        assert_eq!(
            err,
            StationInsightError::Redirected {
                endpoint: StationInsightEndpoint::Status,
                status,
            },
            "HTTP {status} must return Redirected"
        );
        assert_eq!(station.seen().len(), 1, "redirect must not be retried");
        assert_sanitized(
            &err,
            &[
                CANARY,
                TOKEN_ALPHA,
                &trap_location,
                &trap.addr.to_string(),
                &station_url,
            ],
        );
    }

    assert!(
        trap.seen().is_empty(),
        "redirect target must receive zero requests so credentials never leak"
    );
}

#[tokio::test]
async fn errors_sanitize_secrets_bodies_urls_and_malformed_values() {
    let malformed_cases = [
        (
            StationInsightEndpoint::Activity,
            MockHttpReply::raw(200, format!("not json {CANARY}")),
        ),
        (
            StationInsightEndpoint::Activity,
            MockHttpReply::json(200, &json!({ "activeThreads": CANARY })),
        ),
        (
            StationInsightEndpoint::Status,
            MockHttpReply::json(
                200,
                &json!({
                    "status": CANARY,
                    "version": "0.7.2",
                    "uptimeSeconds": 1,
                    "startedAt": "2026-12-14T14:00:00Z",
                    "environmentId": ENV_ALPHA,
                }),
            ),
        ),
        (
            StationInsightEndpoint::Status,
            MockHttpReply::json(
                200,
                &json!({
                    "status": "ok",
                    "version": format!("0.7.2 {CANARY}"),
                    "uptimeSeconds": 1,
                    "startedAt": "2026-12-14T14:00:00Z",
                    "environmentId": ENV_ALPHA,
                }),
            ),
        ),
        (
            StationInsightEndpoint::Status,
            MockHttpReply::json(
                200,
                &json!({
                    "status": "ok",
                    "version": "0.7.2",
                    "uptimeSeconds": 1,
                    "startedAt": CANARY,
                    "environmentId": ENV_ALPHA,
                }),
            ),
        ),
        (
            StationInsightEndpoint::Providers,
            MockHttpReply::json(
                200,
                &json!({
                    "providers": [{
                        "driver": format!("bad {CANARY}"),
                        "instanceId": "codex",
                        "availability": "available",
                        "installedVersion": null,
                        "authStatus": "authenticated",
                    }]
                }),
            ),
        ),
        (
            StationInsightEndpoint::Providers,
            MockHttpReply::json(
                200,
                &json!({
                    "providers": [{
                        "driver": "codex",
                        "instanceId": "codex",
                        "availability": "available",
                        "installedVersion": format!("1.0.0 {CANARY}"),
                        "authStatus": "authenticated",
                    }]
                }),
            ),
        ),
    ];

    for (endpoint, reply) in malformed_cases {
        let station = MockStation::start(move |_| reply.clone()).await;
        let url = station.base_url();
        let addr_str = station.addr.to_string();
        let gateway =
            ScriptedGateway::queue(vec![held_reply(ENV_ALPHA, &url, CANARY, Value::Null)]);
        let client = OrbitFleetClient::new(gateway);
        let err = match endpoint {
            StationInsightEndpoint::Status => client.station_status(ENV_ALPHA).await.unwrap_err(),
            StationInsightEndpoint::Activity => {
                client.station_activity(ENV_ALPHA).await.unwrap_err()
            }
            StationInsightEndpoint::Providers => {
                client.station_providers(ENV_ALPHA).await.unwrap_err()
            }
        };
        assert_eq!(
            err,
            StationInsightError::InvalidResponse {
                endpoint,
                status: Some(200),
            },
            "malformed 200 payload on {endpoint} must be InvalidResponse"
        );
        assert_sanitized(&err, &[CANARY, &url, &addr_str]);
    }
}

#[tokio::test]
async fn bounded_timeout_enforced_on_stalled_station() {
    let slow_station = MockStation::start(|_| MockHttpReply::stall()).await;
    let url = slow_station.base_url();
    let addr_str = slow_station.addr.to_string();
    let gateway = ScriptedGateway::queue(vec![held_reply(ENV_ALPHA, &url, CANARY, Value::Null)]);
    let client = OrbitFleetClient::new(gateway);

    let start = tokio::time::Instant::now();
    let req = HeldSessionRequest::new(ENV_ALPHA).with_limit(Duration::from_millis(150));
    let err = client
        .station_activity_for(&req)
        .await
        .expect_err("stalled Station must time out");
    assert_eq!(
        err,
        StationInsightError::TimedOut {
            endpoint: StationInsightEndpoint::Activity,
        },
        "stalled Station maps to TimedOut"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "timeout must complete promptly"
    );
    assert_sanitized(&err, &[CANARY, &url, &addr_str]);
}

#[tokio::test]
async fn oversized_station_body_is_rejected() {
    let huge = format!(
        "{{\"providers\":[\"{}\"]}}",
        "a".repeat(MAX_STATION_RESPONSE_BYTES + 1024)
    );
    let station = MockStation::start(move |_| MockHttpReply::raw(200, huge.clone())).await;
    let url = station.base_url();
    let gateway =
        ScriptedGateway::queue(vec![held_reply(ENV_ALPHA, &url, TOKEN_ALPHA, Value::Null)]);
    let client = OrbitFleetClient::new(gateway);

    assert_eq!(
        client.station_providers(ENV_ALPHA).await,
        Err(StationInsightError::InvalidResponse {
            endpoint: StationInsightEndpoint::Providers,
            status: Some(200),
        }),
        "oversized response must be rejected"
    );
}
