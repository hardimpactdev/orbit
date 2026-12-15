//! Hub-internal Rust release-layer orchestration facade for `macos.app_sign`.
//!
//! No HTTP or MCP route is registered on the production Gateway router because Orbit does not yet
//! have a live trusted release manifest/approval gate that can verify HTTP-supplied macOS `.app`
//! release bindings. Keeping the production boundary internal to typed Hub Rust release code
//! prevents any general Hub peer or CI caller from bypassing release approval.
//!
//! Agent Station (`Conn Server.app`) is the sole operable release target. Commander
//! (`Conn GPUI.app`) stays in the shared target enum to preserve unsigned preparation, while
//! release signing execution is explicitly refused pending owner decision due to Commander's
//! on-demand CEF framework incompatibility with hardened runtime under the no-entitlements policy.

use std::path::Path;

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use orbit_gateway_core::access::Caller;
use orbit_gateway_core::macos_signing::{
    ApprovedRelease, SignError, SignReleaseRequest, SignedRelease, SigningTimeouts, hub_caller,
    sign_error_to_api, sign_release, sign_release_bytes, sign_release_to_path,
    sign_release_with_timeouts,
};
use tokio::io::AsyncRead;

use crate::AppState;

/// Signs one [`ApprovedRelease`] stream using an explicit Hub control-plane [`Caller`].
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/target refusal, invalid or mismatched
/// input, non-reusable idempotency repeat, timeout, or signing failure.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; intentionally not exposed on the HTTP router until a trusted release approval gate exists"
    )
)]
pub(crate) async fn sign_approved_release<R>(
    state: &AppState,
    caller: &Caller,
    release: ApprovedRelease,
    idempotency_key: impl Into<String>,
    input: R,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    let request = SignReleaseRequest::new(release, idempotency_key)?;
    sign_release(state, caller, request, input).await
}

/// [`sign_approved_release`] with explicit transfer, operation, and cleanup timeouts.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; intentionally not exposed on the HTTP router until a trusted release approval gate exists"
    )
)]
pub(crate) async fn sign_approved_release_with_timeouts<R>(
    state: &AppState,
    caller: &Caller,
    release: ApprovedRelease,
    idempotency_key: impl Into<String>,
    input: R,
    timeouts: SigningTimeouts,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    let request = SignReleaseRequest::new(release, idempotency_key)?;
    sign_release_with_timeouts(state, caller, request, input, timeouts).await
}

/// Signs one in-memory [`ApprovedRelease`] unsigned `.app` ZIP byte slice.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; intentionally not exposed on the HTTP router until a trusted release approval gate exists"
    )
)]
pub(crate) async fn sign_approved_release_bytes(
    state: &AppState,
    caller: &Caller,
    release: ApprovedRelease,
    idempotency_key: impl Into<String>,
    input: &[u8],
) -> Result<SignedRelease, SignError> {
    let request = SignReleaseRequest::new(release, idempotency_key)?;
    sign_release_bytes(state, caller, request, input).await
}

/// Signs one [`ApprovedRelease`] stream by resolving the active Hub control-plane caller.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; intentionally not exposed on the HTTP router until a trusted release approval gate exists"
    )
)]
pub(crate) async fn sign_approved_release_as_hub<R>(
    state: &AppState,
    release: ApprovedRelease,
    idempotency_key: impl Into<String>,
    input: R,
) -> Result<SignedRelease, SignError>
where
    R: AsyncRead + Unpin,
{
    let caller = hub_caller(state).await?;
    sign_approved_release(state, &caller, release, idempotency_key, input).await
}

/// Signs one regular unsigned `.app` ZIP on disk and writes the verified signed ZIP plus its
/// `.sha256` sidecar to `signed_zip_out`.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; intentionally not exposed on the HTTP router until a trusted release approval gate exists"
    )
)]
pub(crate) async fn sign_approved_release_to_path(
    state: &AppState,
    caller: &Caller,
    release: ApprovedRelease,
    idempotency_key: impl Into<String>,
    unsigned_zip: &Path,
    signed_zip_out: &Path,
) -> Result<SignedRelease, SignError> {
    let request = SignReleaseRequest::new(release, idempotency_key)?;
    sign_release_to_path(state, caller, request, unsigned_zip, signed_zip_out).await
}

/// Renders a signing result into an HTTP response using the canonical non-2xx error contract.
///
/// Only a newly signed [`SignedRelease`] returns `200 OK` (`application/zip`). Repeated requests
/// never return `200 OK` JSON: prior failures return their original code and status, running,
/// queued, or busy same-key repeats return `409 operation.in_progress`, and consumed prior
/// successes return `410 macos_signing.artifact_not_retained`.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Canonical HTTP error/response mapping preserved for release-gated transport; not mounted on the production router without an approval gate"
    )
)]
pub(crate) fn render_signed_response(result: Result<SignedRelease, SignError>) -> Response {
    match result {
        Ok(signed) => {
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
            response
        }
        Err(error) => sign_error_to_api(error).into_response(),
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by render_signed_response")
)]
fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(axum::http::HeaderName::from_static(name), header_value);
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use axum::http::{Method, StatusCode, header};
    use chrono::Utc;
    use data_encoding::HEXLOWER;
    use laravel::Application;
    use orbit_gateway_core::macos_signing::{APPROVED_REPOSITORY, ReleaseTarget, error_code};
    use orbit_proto::macos_signing::{
        AppSignOrder, AppSignReceipt, OutputObjectRef, SIGNING_HOST, Sha256Hex, TRUSTED_TEAM_ID,
    };
    use orbit_proto::{ActionError, action, object};
    use serde_json::Value;
    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::api::tests::{GatewayRequests, SERVING_IP, SERVING_NODE, state};
    use crate::bus::{Bus, fake::Agent};
    use crate::db::{self, Status, idempotency as idb};

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const UNSIGNED_ZIP: &[u8] = b"PK\x03\x04gateway-release-unsigned-station";
    const SIGNED_ZIP: &[u8] = b"PK\x03\x04gateway-release-signed-station-ok";

    fn sha256_hex(bytes: &[u8]) -> Sha256Hex {
        Sha256Hex::parse(&HEXLOWER.encode(&Sha256::digest(bytes))).expect("valid sha256")
    }

    fn approved_station(bytes: &[u8]) -> ApprovedRelease {
        ApprovedRelease::new(
            ReleaseTarget::AgentStation,
            APPROVED_REPOSITORY,
            "0.7.8",
            COMMIT,
            sha256_hex(bytes),
        )
        .expect("valid approved station release")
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
                order.validate().expect("order validates");
                assert_eq!(order.release_version, "0.7.8");
                assert_eq!(order.source_commit, COMMIT);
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

    async fn decode_http_error(response: Response) -> (StatusCode, Value) {
        let status = response.status();
        assert!(
            !status.is_success(),
            "repeated or failed signing response must never be 2xx, got {status}"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read error body");
        let body: Value = serde_json::from_slice(&bytes).expect("error JSON");
        (status, body)
    }

    #[laravel::test(app = crate::app::testing)]
    async fn no_http_or_mcp_signing_endpoint_is_exposed_on_production_router(app: Application) {
        let ci_ip = Ipv4Addr::new(10, 44, 0, 55);
        db::access::insert_operator_node("ci-peer", &ci_ip.to_string(), "linux", Utc::now())
            .await
            .expect("insert ci-peer");
        db::access::add_grant("ci-peer", SERVING_NODE, Utc::now())
            .await
            .expect("grant ci-peer");

        let url = format!(
            "/internal/releases/macos/sign?target=agent-station&repository={APPROVED_REPOSITORY}&version=0.7.8&commit={COMMIT}&expected_input_sha256={}",
            sha256_hex(UNSIGNED_ZIP)
        );
        for ip in [SERVING_IP, ci_ip, Ipv4Addr::new(10, 44, 0, 250)] {
            app.request(Method::POST, &url)
                .with_ip(ip)
                .header("Idempotency-Key", "unexposed-route-check")
                .body(UNSIGNED_ZIP.to_vec())
                .await
                .assert_status(StatusCode::NOT_FOUND);
        }

        // Neither the OpenAPI/MCP catalogue nor any public route exposes macOS signing.
        assert!(
            !crate::api::catalogue().iter().any(|op| {
                op.name.contains("macos")
                    || op.name.contains("app_sign")
                    || op.path.contains("macos")
            }),
            "macOS release signing must not appear in the public API or MCP catalogue"
        );
        assert_eq!(crate::api::tests::operation_count().await, 0);
    }

    #[laravel::test(app = signing_app)]
    async fn release_layer_signs_station_refuses_commander_and_enforces_hub_authority(
        app: Application,
    ) {
        let s = state(&app).await;
        let agent = Arc::clone(s.bus.agent().expect("fake agent"));
        seed_mini(&agent).await;

        // Commander release execution is explicitly refused pending owner decision.
        let commander_err = ApprovedRelease::new(
            ReleaseTarget::Commander,
            APPROVED_REPOSITORY,
            "0.7.8",
            COMMIT,
            sha256_hex(UNSIGNED_ZIP),
        )
        .unwrap_err();
        assert_eq!(commander_err.code(), error_code::POLICY_VIOLATION);
        let (status, body) = decode_http_error(render_signed_response(Err(commander_err))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"]["code"], error_code::POLICY_VIOLATION);

        // Non-control-plane peer (even with a gateway grant) is refused.
        let ci_ip = Ipv4Addr::new(10, 44, 0, 55);
        db::access::insert_operator_node("ci-peer", &ci_ip.to_string(), "linux", Utc::now())
            .await
            .expect("insert ci-peer");
        db::access::add_grant("ci-peer", SERVING_NODE, Utc::now())
            .await
            .expect("grant ci-peer");
        let ci_caller = crate::access::caller(ci_ip.into())
            .await
            .expect("lookup")
            .expect("ci caller");
        let err = sign_approved_release_bytes(
            &s,
            &ci_caller,
            approved_station(UNSIGNED_ZIP),
            "release-layer-ci-denied",
            UNSIGNED_ZIP,
        )
        .await
        .unwrap_err();
        let (status, body) = decode_http_error(render_signed_response(Err(err))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], error_code::CALLER_FORBIDDEN);
        assert!(agent.runs().is_empty());

        // Hub control-plane caller signs Agent Station through the release layer.
        let dir = tempfile::tempdir().expect("tempdir");
        let in_path = dir
            .path()
            .join("conn-server-0.7.8-macos-arm64-unsigned.zip");
        let out_path = dir.path().join("conn-server-0.7.8-macos-arm64.zip");
        std::fs::write(&in_path, UNSIGNED_ZIP).expect("write unsigned zip");
        let hub = hub_caller(&s).await.expect("hub caller");
        let signed = sign_approved_release_to_path(
            &s,
            &hub,
            approved_station(UNSIGNED_ZIP),
            "release-layer-station-1",
            &in_path,
            &out_path,
        )
        .await
        .expect("station signing succeeds");
        assert_eq!(signed.archive, SIGNED_ZIP);
        assert_eq!(std::fs::read(&out_path).expect("signed zip"), SIGNED_ZIP);
        assert_eq!(agent.runs().len(), 1);
        assert_eq!(agent.stored_object_count(), 0);
    }

    #[laravel::test(app = signing_app)]
    async fn repeated_requests_never_return_200_json_and_preserve_http_status_and_codes(
        app: Application,
    ) {
        let s = state(&app).await;
        let agent = Arc::clone(s.bus.agent().expect("fake agent"));
        seed_mini(&agent).await;
        let hub = hub_caller(&s).await.expect("hub caller");

        // 1. Original Agent Station signing succeeds with 200 application/zip.
        let first = sign_approved_release_as_hub(
            &s,
            approved_station(UNSIGNED_ZIP),
            "repeat-contract-1",
            std::io::Cursor::new(UNSIGNED_ZIP),
        )
        .await;
        let op_id = first.as_ref().expect("first sign succeeds").operation.id;
        let first_resp = render_signed_response(first);
        assert_eq!(first_resp.status(), StatusCode::OK);
        assert_eq!(
            first_resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/zip")
        );
        let zip_bytes = axum::body::to_bytes(first_resp.into_body(), 1024 * 1024)
            .await
            .expect("zip body");
        assert_eq!(zip_bytes.as_ref(), SIGNED_ZIP);
        assert_eq!(agent.runs().len(), 1);

        // 2. Repeating a succeeded key returns explicit non-2xx 410 artifact_not_retained (NEVER 200 JSON).
        let repeat_ok = sign_approved_release_bytes(
            &s,
            &hub,
            approved_station(UNSIGNED_ZIP),
            "repeat-contract-1",
            UNSIGNED_ZIP,
        )
        .await;
        let (status, body) = decode_http_error(render_signed_response(repeat_ok)).await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["error"]["code"], error_code::ARTIFACT_NOT_RETAINED);
        assert_eq!(body["error"]["details"]["operation_id"], op_id.to_string());
        assert_eq!(
            body["error"]["details"]["receipt"]["sha256"],
            sha256_hex(SIGNED_ZIP).as_str()
        );
        assert_eq!(agent.runs().len(), 1);

        // 3. Reusing the key with different ZIP bytes returns 409 operation.idempotency_conflict.
        let other_zip = b"PK\x03\x04different-unsigned-station-zip";
        let conflict = sign_approved_release_bytes(
            &s,
            &hub,
            approved_station(other_zip),
            "repeat-contract-1",
            other_zip,
        )
        .await;
        let (status, body) = decode_http_error(render_signed_response(conflict)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "operation.idempotency_conflict");
        assert_eq!(agent.runs().len(), 1);

        // 4. Concurrent same-key request while an operation is in-flight is rejected immediately with 409 operation.in_progress.
        agent.hold_kind(action::MACOS_APP_SIGN);
        let s_bg = s.clone();
        let hub_bg = hub.clone();
        let inflight = laravel::task::spawn(async move {
            sign_approved_release_bytes(
                &s_bg,
                &hub_bg,
                approved_station(UNSIGNED_ZIP),
                "repeat-in-flight-1",
                UNSIGNED_ZIP,
            )
            .await
        });
        agent.wait_for_held_receipt().await;

        let busy_same_key = tokio::time::timeout(
            Duration::from_secs(2),
            sign_approved_release_bytes(
                &s,
                &hub,
                approved_station(UNSIGNED_ZIP),
                "repeat-in-flight-1",
                UNSIGNED_ZIP,
            ),
        )
        .await
        .expect("same-key busy must reject immediately, never block");
        let (status, body) = decode_http_error(render_signed_response(busy_same_key)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "operation.in_progress");
        assert!(body["error"]["details"]["operation_id"].is_string());

        s.bus.release_held();
        let finished = inflight
            .await
            .expect("join inflight")
            .expect("inflight succeeds");
        assert_eq!(finished.archive, SIGNED_ZIP);

        // 4b. Explicit timeouts through the release layer return 504 operation.timed_out.
        agent.hold_kind(action::MACOS_APP_SIGN);
        let timed_out = sign_approved_release_with_timeouts(
            &s,
            &hub,
            approved_station(UNSIGNED_ZIP),
            "repeat-timeout-1",
            std::io::Cursor::new(UNSIGNED_ZIP),
            SigningTimeouts {
                transfer: Duration::from_millis(50),
                operation: Duration::from_millis(50),
                cleanup: Duration::from_secs(2),
            },
        )
        .await;
        let (status, body) = decode_http_error(render_signed_response(timed_out)).await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body["error"]["code"], "operation.timed_out");
        agent.hold(false);
        agent.drain_pending();

        // 5. Stored Running and Queued operations return 409 operation.in_progress (NEVER 200 JSON).
        let stored_record = idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            "repeat-contract-1",
        )
        .await
        .expect("lookup")
        .expect("record exists");
        for status_value in [Status::Running, Status::Queued] {
            db::sql("UPDATE operations SET status = ?1 WHERE id = ?2")
                .expect("update status")
                .bind(status_value.as_str())
                .bind(stored_record.operation_id.to_string())
                .update()
                .await
                .expect("set status");
            let res = sign_approved_release_bytes(
                &s,
                &hub,
                approved_station(UNSIGNED_ZIP),
                "repeat-contract-1",
                UNSIGNED_ZIP,
            )
            .await;
            let (status, body) = decode_http_error(render_signed_response(res)).await;
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "stored {status_value:?} must map to 409"
            );
            assert_eq!(body["error"]["code"], "operation.in_progress");
            assert_eq!(body["error"]["details"]["operation_id"], op_id.to_string());
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn repeated_failed_signing_returns_original_code_and_http_status(app: Application) {
        let mode: Arc<Mutex<(&'static str, StatusCode)>> = Arc::new(Mutex::new((
            error_code::IDENTITY_UNAVAILABLE,
            StatusCode::SERVICE_UNAVAILABLE,
        )));
        let mode_cb = Arc::clone(&mode);
        let agent = Agent::new_with_node(move |_node, _kind, _params| {
            let (code, _) = *mode_cb.lock().expect("mode");
            Err(ActionError::coded(code, format!("simulated {code}")))
        });

        let ts = state(&app).await;
        let mut s = (*ts).clone();
        s.bus =
            Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(Arc::clone(&agent)));
        seed_mini(&agent).await;
        let hub = hub_caller(&s).await.expect("hub caller");

        for (idx, (code, expected_status)) in [
            (
                error_code::IDENTITY_UNAVAILABLE,
                StatusCode::SERVICE_UNAVAILABLE,
            ),
            (
                error_code::POLICY_VIOLATION,
                StatusCode::UNPROCESSABLE_ENTITY,
            ),
            (error_code::VERIFY_FAILED, StatusCode::BAD_GATEWAY),
            ("operation.timed_out", StatusCode::GATEWAY_TIMEOUT),
            (orbit_proto::rpc::CANCELLED, StatusCode::CONFLICT),
        ]
        .into_iter()
        .enumerate()
        {
            *mode.lock().expect("mode") = (code, expected_status);
            let key = format!("repeat-fail-case-{idx}");

            let first = sign_approved_release_bytes(
                &s,
                &hub,
                approved_station(UNSIGNED_ZIP),
                &key,
                UNSIGNED_ZIP,
            )
            .await;
            let (first_status, first_body) = decode_http_error(render_signed_response(first)).await;
            assert_eq!(first_status, expected_status, "initial {code}");
            assert_eq!(first_body["error"]["code"], code);

            let runs_before = agent.runs().len();
            let repeat = sign_approved_release_bytes(
                &s,
                &hub,
                approved_station(UNSIGNED_ZIP),
                &key,
                UNSIGNED_ZIP,
            )
            .await;
            let (repeat_status, repeat_body) =
                decode_http_error(render_signed_response(repeat)).await;
            assert_eq!(repeat_status, expected_status, "repeat {code}");
            assert_eq!(repeat_body["error"]["code"], code);
            assert_eq!(
                repeat_body["error"]["details"]["operation_id"],
                first_body["error"]["details"]["operation_id"]
            );
            assert_eq!(
                agent.runs().len(),
                runs_before,
                "failed repeat must not re-run on mini"
            );
            assert_eq!(agent.stored_object_count(), 0);
        }
    }
}
