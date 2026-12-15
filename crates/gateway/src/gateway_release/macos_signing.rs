//! Internal Hub-only HTTP release entry point for authorized macOS `.app` signing on `mini`.
//!
//! Registered directly on the Gateway router (outside `catalogue()`, `docs/openapi.json`, and
//! MCP, following [`crate::model_forwarder`]) so there is no public management service, policy
//! CRUD API, or separate permanent store. Reuses WireGuard peer authentication
//! (`identify_caller`), browser origin/Host enforcement, strict Hub control-plane authorization
//! (`has_control_plane_authority`), `Idempotency-Key` validation and storage, existing Gateway
//! `operations`, sealed JetStream orders, and JetStream object transfer channels.

use std::io;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Query;
use axum::extract::rejection::QueryRejection;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures::TryStreamExt as _;
use laravel::container::Inject;
use laravel::http::middleware::{LimitBody, Timeout};
use laravel::http::{Next, Request, middleware};
use laravel::routing::Router;
use orbit_gateway_core::access::Caller;
use orbit_gateway_core::macos_signing::{
    ReleaseTarget, SignError, SignOutcome, SignReleaseRequest, authorize_caller, error_code,
    sign_release,
};
use orbit_proto::macos_signing::Sha256Hex;
use serde::Deserialize;
use serde_json::json;
use tokio_util::io::StreamReader;

use crate::AppState;
use crate::api::{ApiError, ApiResult, idempotency};

/// Internal Hub-only release signing endpoint path.
pub(crate) const ROUTE_PATH: &str = "/internal/releases/macos/sign";

/// Extra margin above the agent action timeout for streaming the unsigned and signed archives.
const ROUTE_TIMEOUT: Duration = Duration::from_secs(
    orbit_proto::macos_signing::ACTION_TIMEOUT.as_secs()
        + crate::operations::ACTION_TIMEOUT.as_secs()
        + 60,
);

/// Registers the internal Hub-only macOS release signing route directly on the Gateway router,
/// outside the public OpenAPI catalogue and MCP tool surface.
pub(crate) fn routes(router: &mut Router) {
    router
        .middleware(LimitBody::none())
        .middleware(Timeout::after(ROUTE_TIMEOUT))
        .middleware(crate::api::identify_caller)
        .middleware(require_hub_control_plane)
        .group(|router| {
            router.post(ROUTE_PATH, sign);
        });
}

#[middleware]
async fn require_hub_control_plane(
    state: Inject<AppState>,
    request: Request,
    next: Next,
) -> laravel::http::Response {
    match admit(&state, &request).await {
        Ok(()) => next.run(request).await,
        Err(error) => laravel::http::Response::from_http(error.into_response()),
    }
}

async fn admit(state: &AppState, request: &Request) -> ApiResult<()> {
    let caller = request.extension::<Caller>().ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })?;
    if !crate::api::browser_origin_allowed(request) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.origin_forbidden",
            "Cross-origin browser requests are forbidden.",
        ));
    }
    authorize_caller(state, caller)
        .await
        .map_err(sign_error_to_api)
}

/// Strictly closed query metadata for [`ROUTE_PATH`]; rejects unknown keys so callers cannot
/// supply arbitrary nodes, teams, certificate identities, bundle IDs, helpers, flags, or commands.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SignQuery {
    target: ReleaseTarget,
    repository: String,
    version: String,
    commit: String,
    #[serde(default)]
    expected_input_sha256: Option<Sha256Hex>,
}

async fn sign(
    state: Inject<AppState>,
    axum::extract::Extension(caller): axum::extract::Extension<Caller>,
    headers: HeaderMap,
    query: Result<Query<SignQuery>, QueryRejection>,
    body: Body,
) -> ApiResult<Response> {
    let Query(query) = query
        .map_err(|err| ApiError::validation("query", format!("invalid signing query: {err}")))?;
    let key = idempotency::select_idempotency_key(
        headers
            .get_all(idempotency::HEADER)
            .iter()
            .map(|value| value.to_str().unwrap_or_default()),
    )?
    .ok_or_else(|| {
        ApiError::validation(
            "Idempotency-Key",
            "Idempotency-Key header is required for macOS release signing.",
        )
    })?
    .to_owned();

    let request = SignReleaseRequest {
        target: query.target,
        repository: query.repository,
        version: query.version,
        commit: query.commit,
        idempotency_key: key,
        expected_input_sha256: query.expected_input_sha256,
    };

    let stream = body.into_data_stream().map_err(io::Error::other);
    let reader = StreamReader::new(stream);

    let outcome = sign_release(&state, &caller, request, reader)
        .await
        .map_err(sign_error_to_api)?;

    Ok(render_outcome(outcome))
}

fn render_outcome(outcome: SignOutcome) -> Response {
    match outcome {
        SignOutcome::Signed(signed) => {
            let mut response = (StatusCode::OK, signed.archive).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            insert_header(
                headers,
                "x-orbit-operation-id",
                &signed.operation.id.to_string(),
            );
            insert_header(
                headers,
                "x-orbit-signed-sha256",
                signed.receipt.sha256.as_str(),
            );
            insert_header(
                headers,
                "x-orbit-signed-bytes",
                &signed.receipt.bytes.to_string(),
            );
            insert_header(headers, "x-orbit-bundle-id", &signed.receipt.bundle_id);
            insert_header(headers, "x-orbit-team-id", &signed.receipt.team_id);
            headers.insert(
                axum::http::HeaderName::from_static("x-orbit-signing-replay"),
                HeaderValue::from_static("false"),
            );
            response
        }
        SignOutcome::Replayed(replayed) => {
            let body = axum::Json(json!({
                "data": {
                    "replayed": true,
                    "operation": replayed.operation,
                    "receipt": replayed.receipt,
                }
            }));
            let mut response = (StatusCode::OK, body).into_response();
            let headers = response.headers_mut();
            insert_header(
                headers,
                "x-orbit-operation-id",
                &replayed.operation.id.to_string(),
            );
            headers.insert(
                axum::http::HeaderName::from_static("x-orbit-signing-replay"),
                HeaderValue::from_static("true"),
            );
            response
        }
    }
}

fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(axum::http::HeaderName::from_static(name), header_value);
    }
}

fn sign_error_to_api(error: SignError) -> ApiError {
    match error {
        SignError::Forbidden { message, .. } => {
            ApiError::new(StatusCode::FORBIDDEN, error_code::CALLER_FORBIDDEN, message)
        }
        SignError::PolicyViolation(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::POLICY_VIOLATION,
            message,
        ),
        SignError::ValidationFailed(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::VALIDATION_FAILED,
            message,
        ),
        SignError::NodeUnavailable { code, message } => {
            let status = if code == error_code::HOST_REFUSED {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::SERVICE_UNAVAILABLE
            };
            ApiError::new(status, code, message)
        }
        SignError::Busy(message) => ApiError::conflict("operation.target_busy", message),
        SignError::IdempotencyConflict(message) => {
            ApiError::conflict("operation.idempotency_conflict", message)
        }
        SignError::ArchiveInvalid(message) => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::ARCHIVE_INVALID,
            message,
        ),
        SignError::InputDigestMismatch { expected, actual } => ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INPUT_MISMATCH,
            format!("unsigned input SHA-256 {actual} did not match expected {expected}"),
        ),
        SignError::TransferFailed { code, message } => {
            ApiError::new(StatusCode::BAD_GATEWAY, code, message)
        }
        SignError::OperationFailed { code, message, .. } => {
            ApiError::new(StatusCode::BAD_GATEWAY, static_error_code(&code), message)
        }
        SignError::Internal(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
        }
    }
}

fn static_error_code(code: &str) -> &'static str {
    match code {
        error_code::VALIDATION_FAILED => error_code::VALIDATION_FAILED,
        error_code::HOST_REFUSED => error_code::HOST_REFUSED,
        error_code::SESSION_UNAVAILABLE => error_code::SESSION_UNAVAILABLE,
        error_code::IDENTITY_UNAVAILABLE => error_code::IDENTITY_UNAVAILABLE,
        error_code::INPUT_UNAVAILABLE => error_code::INPUT_UNAVAILABLE,
        error_code::INPUT_MISMATCH => error_code::INPUT_MISMATCH,
        error_code::ARCHIVE_INVALID => error_code::ARCHIVE_INVALID,
        error_code::POLICY_VIOLATION => error_code::POLICY_VIOLATION,
        error_code::SIGN_FAILED => error_code::SIGN_FAILED,
        error_code::VERIFY_FAILED => error_code::VERIFY_FAILED,
        error_code::OUTPUT_FAILED => error_code::OUTPUT_FAILED,
        error_code::BAD_RECEIPT => error_code::BAD_RECEIPT,
        error_code::OUTPUT_UNAVAILABLE => error_code::OUTPUT_UNAVAILABLE,
        error_code::OUTPUT_MISMATCH => error_code::OUTPUT_MISMATCH,
        "operation.timed_out" => "operation.timed_out",
        "node.offline" => "node.offline",
        "node.not_found" => "node.not_found",
        orbit_proto::rpc::CANCELLED => orbit_proto::rpc::CANCELLED,
        _ => error_code::SIGN_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};

    use axum::http::{Method, StatusCode};
    use chrono::Utc;
    use data_encoding::HEXLOWER;
    use laravel::Application;
    use orbit_gateway_core::macos_signing::APPROVED_REPOSITORY;
    use orbit_proto::macos_signing::{
        AppSignOrder, AppSignReceipt, OutputObjectRef, SIGNING_HOST, Sha256Hex, TRUSTED_TEAM_ID,
    };
    use orbit_proto::{action, object};
    use serde_json::Value;
    use sha2::{Digest as _, Sha256};

    use super::ROUTE_PATH;
    use crate::api::tests::{GatewayRequests, SERVING_IP, SERVING_NODE, state};
    use crate::bus::{Bus, fake::Agent};
    use crate::db;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const UNSIGNED_ZIP: &[u8] = b"PK\x03\x04gateway-http-unsigned-app";
    const SIGNED_ZIP: &[u8] = b"PK\x03\x04gateway-http-signed-app-ok";

    fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
        Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
    }

    fn signing_app() -> Application {
        crate::app::testing_with(|s| {
            let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
            let slot_cb = Arc::clone(&slot);
            let agent = Agent::new_with_node(move |node, kind, params| {
                assert_eq!(node, SIGNING_HOST);
                assert_eq!(kind, action::MACOS_APP_SIGN);
                let order: AppSignOrder =
                    serde_json::from_value(params.clone()).expect("valid AppSignOrder");
                let agent = slot_cb
                    .lock()
                    .expect("slot")
                    .clone()
                    .expect("agent installed");
                let out_bucket = object::out_bucket("orbit", node);
                agent.put_object(
                    &out_bucket,
                    order.output_object.as_str(),
                    SIGNED_ZIP.to_vec(),
                );
                let receipt = AppSignReceipt {
                    bundle: order.bundle,
                    bundle_id: order.expected_bundle_id,
                    team_id: TRUSTED_TEAM_ID.into(),
                    signed_helpers: order.helpers,
                    sha256: sha256_hex(SIGNED_ZIP),
                    bytes: SIGNED_ZIP.len() as u64,
                    output: OutputObjectRef {
                        bucket: out_bucket,
                        object: order.output_object,
                    },
                };
                Ok(serde_json::to_value(receipt).expect("receipt json"))
            });
            *slot.lock().expect("slot") = Some(Arc::clone(&agent));
            s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    async fn seed_mini(agent: &Agent) {
        let seal = agent.seal_key(SIGNING_HOST);
        db::sql(
            "INSERT INTO nodes (name, host, wireguard_ip, platform, agent, seal_key, created_at)
             VALUES (?1, ?2, ?2, 'macos', 1, ?3, ?4)",
        )
        .expect("insert mini")
        .bind(SIGNING_HOST)
        .bind("10.44.0.20")
        .bind(seal)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .expect("insert mini");
        crate::presence::test_heartbeat(SIGNING_HOST, Utc::now())
            .await
            .expect("heartbeat mini");
    }

    fn station_url(extra: &str) -> String {
        let expected = sha256_hex(UNSIGNED_ZIP);
        format!(
            "{ROUTE_PATH}?target=agent-station&repository={APPROVED_REPOSITORY}&version=0.7.8&commit={COMMIT}&expected_input_sha256={expected}{extra}"
        )
    }

    #[laravel::test(app = signing_app)]
    async fn internal_route_enforces_hub_boundary_idempotency_and_closed_query(app: Application) {
        let s = state(&app).await;
        let agent = Arc::clone(s.bus.agent().expect("fake agent"));
        seed_mini(&agent).await;

        // Register a CI peer with a gateway grant; it must still be refused by the Hub-only boundary.
        let ci_ip = Ipv4Addr::new(10, 44, 0, 55);
        db::access::insert_operator_node("ci-peer", &ci_ip.to_string(), "linux", Utc::now())
            .await
            .expect("insert ci-peer");
        db::access::add_grant("ci-peer", SERVING_NODE, Utc::now())
            .await
            .expect("grant ci-peer");

        // 1. Unknown peer refused.
        app.request(Method::POST, station_url(""))
            .with_ip(Ipv4Addr::new(10, 44, 0, 250))
            .header("Idempotency-Key", "http-unauth-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "peer.identity_unknown");

        // 2. Non-control-plane peer (even with gateway grant) refused.
        app.request(Method::POST, station_url(""))
            .with_ip(ci_ip)
            .header("Idempotency-Key", "http-ci-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "macos_signing.caller_forbidden");

        // 3. Cross-origin browser request refused even from Hub IP.
        app.request(Method::POST, station_url(""))
            .with_ip(SERVING_IP)
            .header("origin", "https://evil.example")
            .header("Idempotency-Key", "http-origin-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "peer.origin_forbidden");

        // 4. Arbitrary extra query parameter (identity/flags/node selection) refused.
        app.request(Method::POST, station_url("&node=other"))
            .with_ip(SERVING_IP)
            .header("Idempotency-Key", "http-extra-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "validation.failed");

        // 5. Missing Idempotency-Key refused.
        app.request(Method::POST, station_url(""))
            .with_ip(SERVING_IP)
            .body(UNSIGNED_ZIP.to_vec())
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "validation.failed");

        assert!(agent.runs().is_empty());

        // 6. Hub control-plane caller signs and receives verified ZIP + headers.
        let res = app
            .request(Method::POST, station_url(""))
            .with_ip(SERVING_IP)
            .header("Idempotency-Key", "http-sign-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await;
        res.assert_ok()
            .assert_header("content-type", "application/zip")
            .assert_header("x-orbit-signing-replay", "false")
            .assert_header("x-orbit-signed-sha256", sha256_hex(SIGNED_ZIP).as_str())
            .assert_header("x-orbit-bundle-id", "com.nckrtl.conn-server")
            .assert_header("x-orbit-team-id", TRUSTED_TEAM_ID);
        let op_id = res
            .headers()
            .get("x-orbit-operation-id")
            .and_then(|v| v.to_str().ok())
            .expect("operation id header")
            .to_owned();
        assert_eq!(res.text().as_bytes(), SIGNED_ZIP);
        assert_eq!(agent.runs().len(), 1);
        assert_eq!(agent.stored_object_count(), 0);

        // 7. Replay with same Idempotency-Key returns JSON replay without re-running on mini.
        let replay = app
            .request(Method::POST, station_url(""))
            .with_ip(SERVING_IP)
            .header("Idempotency-Key", "http-sign-1")
            .body(UNSIGNED_ZIP.to_vec())
            .await;
        replay
            .assert_ok()
            .assert_header("x-orbit-signing-replay", "true")
            .assert_header("x-orbit-operation-id", &op_id);
        let body: Value = serde_json::from_str(&replay.text()).expect("replay json");
        assert_eq!(body["data"]["replayed"], true);
        assert_eq!(body["data"]["operation"]["id"], op_id);
        assert_eq!(agent.runs().len(), 1);

        // 8. Reusing key with different ZIP bytes conflicts with 409.
        let different = b"PK\x03\x04other-zip-bytes";
        let diff_url = format!(
            "{ROUTE_PATH}?target=agent-station&repository={APPROVED_REPOSITORY}&version=0.7.8&commit={COMMIT}&expected_input_sha256={}",
            sha256_hex(different)
        );
        app.request(Method::POST, diff_url)
            .with_ip(SERVING_IP)
            .header("Idempotency-Key", "http-sign-1")
            .body(different.to_vec())
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "operation.idempotency_conflict");
        assert_eq!(agent.runs().len(), 1);
    }
}
