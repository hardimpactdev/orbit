//! Hub-internal Rust release-layer orchestration facade and temporary one-time operator proof
//! route for `macos.app_sign`.
//!
//! General macOS release signing remains internal to trusted Hub Rust orchestration under strict
//! control-plane authority ([`orbit_hub_core::macos_signing::authorize_caller`]). No public
//! HTTP API operation, MCP tool, or generic `node:action` passthrough is exposed.
//!
//! Because the serving Hub has no interactive operator shell, [`routes`] mounts one temporary,
//! private, non-catalogue internal route ([`CONN_SERVER_PROOF_ROUTE`]) strictly pinned to one
//! immutable Conn Server `0.7.7` unsigned ZIP artifact. That proof route admits only the
//! canonical WireGuard operator node `nick` (`macos`, registered canonical WireGuard public key,
//! and explicit active `node_access` grants to both the active `hub` node and `mini`), denies
//! all browser requests, requires a fresh strict detached Ed25519 approval signature verified
//! against the pinned one-time public verification key, enforces hard proof expiry and a durable
//! one-shot Operation guard, verifies exact byte length and SHA-256 before dispatch, and invokes
//! core Hub signing without weakening core authorization.
//!
//! Conn Server (`Conn Server.app`) is the sole operable release target. Conn
//! (`Conn.app`) stays in the shared target enum to preserve unsigned preparation, while
//! release signing execution is explicitly refused pending owner decision due to Conn's
//! on-demand CEF framework incompatibility with hardened runtime under the no-entitlements policy.

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request as AxumRequest;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use chrono::Utc;
use data_encoding::HEXLOWER;
use ed25519_dalek::{Signature, VerifyingKey};
use futures::StreamExt as _;
use laravel::container::Inject;
use laravel::http::middleware::{LimitBody, Timeout};
use laravel::routing::Router;
use orbit_hub_core::access::{self, Caller};
use orbit_hub_core::api::{ApiError, canonical_wireguard_key, constant_time_eq, identify_caller};
use orbit_hub_core::db::{self, Operation, Status, idempotency as idb};
use orbit_hub_core::locks::{Key, ResourceKind};
use orbit_hub_core::macos_signing::{
    APPROVED_REPOSITORY, ApprovedRelease, ReleaseTarget, SignError, SignReleaseRequest,
    SignedRelease, SigningTimeouts, error_code, hub_caller, resolve_signing_node,
    sign_error_to_api, sign_release, sign_release_bytes, sign_release_to_path,
    sign_release_with_timeouts,
};
use orbit_hub_core::operations;
use orbit_proto::action;
use orbit_proto::macos_signing::{AppSignReceipt, Sha256Hex};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncRead;
use uuid::Uuid;

use crate::AppState;

/// Private non-catalogue internal route for the single approved Conn Server `0.7.7` signing
/// proof. Lives under `/api/v1/internal/` solely so the private HTTPS edge proxy forwards it to
/// the Hub, while remaining outside the public API catalogue, `/api/v1` `Api` middleware, OpenAPI,
/// and MCP.
pub(crate) const CONN_SERVER_PROOF_ROUTE: &str =
    "/api/v1/internal/macos-signing/proof/conn-server-0.7.7";

/// Request header carrying the signed ASCII decimal Unix epoch seconds timestamp.
pub(crate) const PROOF_TIMESTAMP_HEADER: &str = "x-orbit-proof-timestamp";

/// Request header carrying the standard Base64-encoded 64-byte detached Ed25519 approval
/// signature.
pub(crate) const PROOF_SIGNATURE_HEADER: &str = "x-orbit-proof-signature";

/// Domain separator prefix of the canonical operator approval payload.
pub(crate) const PROOF_APPROVAL_DOMAIN: &str = "orbit-macos-signing-proof-v1";

/// Machine-readable error code returned once the hard proof expiry timestamp has passed.
pub(crate) const PROOF_EXPIRED_CODE: &str = "macos_signing.proof_expired";

/// Maximum age of a signed operator approval timestamp (5 minutes).
pub(crate) const PROOF_APPROVAL_MAX_AGE_SECS: i64 = 300;

/// Maximum tolerated future clock skew on a signed operator approval timestamp (30 seconds).
pub(crate) const PROOF_APPROVAL_MAX_FUTURE_SKEW_SECS: i64 = 30;

/// Local ZIP file header signature (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Exact length of standard RFC 4648 padded Base64 for a 64-byte Ed25519 signature.
const ED25519_SIGNATURE_BASE64_LEN: usize = 88;

/// Environment variable configuring the canonical WireGuard macOS operator node permitted to
/// invoke the internal signing proof route when `ConnServerProofSpec::operator_node` is not explicitly
/// pinned in a test override. Unset fails closed.
pub(crate) const ENV_SIGNING_PROOF_OPERATOR_NODE: &str = "ORBIT_SIGNING_PROOF_OPERATOR_NODE";

fn configured_signing_proof_operator_node() -> Option<String> {
    std::env::var(ENV_SIGNING_PROOF_OPERATOR_NODE)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Immutable specification for a single pinned macOS signing proof artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnServerProofSpec {
    /// Fixed internal HTTP route bound into the canonical operator approval payload.
    pub route: &'static str,
    /// Optional explicit canonical WireGuard operator node permitted to invoke the proof route;
    /// falls back to [`ENV_SIGNING_PROOF_OPERATOR_NODE`] (failing closed when unset).
    pub operator_node: Option<&'static str>,
    /// Closed macOS release target (`ConnServer`).
    pub target: ReleaseTarget,
    /// `CFBundleIdentifier` inside the pinned archive, which predates the current default.
    pub bundle_id: &'static str,
    /// Approved source repository (`hardimpactdev/orbit`).
    pub repository: &'static str,
    /// Pinned semantic release version (`0.7.7`).
    pub version: &'static str,
    /// Pinned 40-character lowercase Git commit SHA.
    pub source_commit: &'static str,
    /// Exact expected byte length of the unsigned inner `.app` ZIP archive.
    pub unsigned_bytes: u64,
    /// Exact expected 64-character lowercase SHA-256 hex digest of the unsigned inner ZIP.
    pub unsigned_sha256: &'static str,
    /// Server-owned stable one-use idempotency key (1..=128 ASCII chars per `idb::is_valid_key`).
    pub idempotency_key: &'static str,
    /// Pinned 32-byte Ed25519 public verification key (64 lowercase hex chars).
    pub public_key_hex: &'static str,
    /// Hard UTC Unix timestamp after which the proof route permanently refuses requests (`410`).
    pub expires_at_unix: i64,
}

/// Fixed approved proof-only specification for Conn Server `0.7.7`.
///
/// Provenance: `hardimpactdev/orbit` `main` dry run `49512750516`, artifact `16867467394`
/// (proof-only approval; no release attestation).
pub(crate) const APPROVED_CONN_SERVER_PROOF: ConnServerProofSpec = ConnServerProofSpec {
    route: CONN_SERVER_PROOF_ROUTE,
    operator_node: None,
    target: ReleaseTarget::ConnServer,
    bundle_id: ReleaseTarget::ConnServer.policy().bundle.bundle_id(),
    repository: APPROVED_REPOSITORY,
    version: "0.7.7",
    source_commit: "a45eea0f8018a427559b236e70d9c4165bebef39",
    unsigned_bytes: 19_667_715,
    unsigned_sha256: "01a695e37d75c955e0958eace38d6e7bab9b45126098020428e47c694b05135a",
    idempotency_key: "proof:station:0.7.7:a45eea0f8018a427559b236e70d9c4165bebef39:01a695e37d75c955e0958eace38d6e7bab9b45126098020428e47c694b05135a",
    public_key_hex: "73eccd782df56d84d13eb1fe113af862b0a8436394a9766725b5e75595649baa",
    // Hard proof expiry: 2026-12-18T17:00:00Z (72-hour bounded window after merge).
    expires_at_unix: 1_797_613_200,
};

/// Test-only override container installed on isolated test applications. Never compiled into
/// production Hub builds.
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct TestProofOverride {
    inner: std::sync::Arc<std::sync::Mutex<Option<TestProofConfig>>>,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct TestProofConfig {
    pub spec: ConnServerProofSpec,
    pub timeouts: SigningTimeouts,
    pub now_unix: Option<i64>,
    pub after_body_now_unix: Option<i64>,
}

#[cfg(test)]
impl TestProofOverride {
    pub(crate) fn set(&self, config: TestProofConfig) {
        *self.inner.lock().expect("test proof override lock") = Some(config);
    }

    fn get(&self) -> Option<TestProofConfig> {
        *self.inner.lock().expect("test proof override lock")
    }
}

/// Total HTTP route timeout covering all inner transfer, signing, and cleanup budgets plus margin.
///
/// Sum:
/// - 180 s bounded request body read (`TRANSFER_TIMEOUT`)
/// - 180 s Hub-to-JetStream input staging (`TRANSFER_TIMEOUT`)
/// - 180 s out-bucket preparation (`TRANSFER_TIMEOUT`)
/// - 1,170 s spawned signing Operation (`990 s` `macos.app_sign` order + `180 s` output download)
/// - 30 s temporary object cleanup (`2 * 15 s` `CLEANUP_TIMEOUT`)
/// - 30 s outer safety margin
///
/// Total = 1,770 seconds.
pub(crate) fn proof_route_timeout() -> Duration {
    let defaults = SigningTimeouts::default();
    defaults.transfer * 3 + defaults.operation + defaults.cleanup * 2 + Duration::from_secs(30)
}

/// Registers the private, non-catalogue Conn Server `0.7.7` operator proof route directly on the
/// Hub router (outside the `Api` catalogue, `/api/v1` `Api` middleware, `docs/openapi.json`,
/// and MCP). The literal path sits under `/api/v1/internal/` solely so the private HTTPS edge
/// proxy forwards it to the Hub instead of dropping paths outside `/api/v1/` with a front-door 404.
///
/// Uses a hard framework [`LimitBody::bytes`] bound equal to the exact pinned unsigned ZIP length
/// (`19,667,715` bytes) rather than disabling body limits, and extracts [`AxumRequest`] directly
/// so the framework never eagerly buffers or parses JSON/multipart bodies before authorization and
/// detached Ed25519 signature verification run.
pub(crate) fn routes(router: &mut Router) {
    let exact_limit = usize::try_from(APPROVED_CONN_SERVER_PROOF.unsigned_bytes)
        .expect("pinned proof archive byte size fits usize");
    router
        .middleware(LimitBody::bytes(exact_limit))
        .middleware(Timeout::after(proof_route_timeout()))
        .middleware(identify_caller)
        .group(|router| {
            router.post(CONN_SERVER_PROOF_ROUTE, sign_conn_server_proof);
        });
}

/// Builds the exact canonical domain-separated bytes signed by the operator with pure Ed25519
/// (`openssl pkeyutl -sign -rawin`).
pub(crate) fn canonical_approval_bytes(
    spec: &ConnServerProofSpec,
    operator_node: &str,
    team_id: &str,
    timestamp_unix: i64,
) -> String {
    let policy = spec.target.policy();
    format!(
        "{PROOF_APPROVAL_DOMAIN}\n\
         POST {}\n\
         caller={}\n\
         repository={}\n\
         target={}\n\
         bundle={}\n\
         bundle_id={}\n\
         team_id={}\n\
         version={}\n\
         commit={}\n\
         unsigned_bytes={}\n\
         unsigned_sha256={}\n\
         timestamp={timestamp_unix}\n",
        spec.route,
        operator_node,
        spec.repository,
        policy.id,
        policy.bundle_name(),
        spec.bundle_id,
        team_id,
        spec.version,
        spec.source_commit,
        spec.unsigned_bytes,
        spec.unsigned_sha256,
    )
}

async fn active_proof() -> (ConnServerProofSpec, SigningTimeouts, i64, Option<i64>) {
    #[cfg(test)]
    if let Ok(override_svc) = laravel::container::resolve::<TestProofOverride>().await
        && let Some(cfg) = override_svc.get()
    {
        return (
            cfg.spec,
            cfg.timeouts,
            cfg.now_unix.unwrap_or_else(|| Utc::now().timestamp()),
            cfg.after_body_now_unix,
        );
    }
    (
        APPROVED_CONN_SERVER_PROOF,
        SigningTimeouts::default(),
        Utc::now().timestamp(),
        None,
    )
}

async fn sign_conn_server_proof(state: Inject<AppState>, request: AxumRequest) -> Response {
    let (spec, timeouts, now_unix, after_body_now_unix) = active_proof().await;
    let caller_name = request
        .extensions()
        .get::<Caller>()
        .map(|c| c.node.clone())
        .unwrap_or_default();

    let result = handle_conn_server_proof(
        &state,
        spec,
        timeouts,
        now_unix,
        after_body_now_unix,
        request,
    )
    .await;
    match result {
        Ok(signed) => {
            tracing::info!(
                caller = %caller_name,
                operation_id = %signed.operation.id,
                version = spec.version,
                signed_bytes = signed.receipt.bytes,
                signed_sha256 = %signed.receipt.sha256,
                "completed private macOS Conn Server signing proof"
            );
            render_proof_response(spec, signed)
        }
        Err(error) => {
            tracing::warn!(
                caller = %caller_name,
                error_code = error.code,
                status = error.status().as_u16(),
                "refused or failed private macOS Conn Server signing proof"
            );
            private_response(error.into_response())
        }
    }
}

async fn handle_conn_server_proof(
    state: &AppState,
    spec: ConnServerProofSpec,
    timeouts: SigningTimeouts,
    now_unix: i64,
    after_body_now_unix: Option<i64>,
    request: AxumRequest,
) -> Result<SignedRelease, ApiError> {
    let (parts, body) = request.into_parts();

    // 1. Authenticated WireGuard peer identity (resolved by `identify_caller` via socket peer or
    //    fail-closed `ORBIT_TRUSTED_PROXIES`).
    let caller = parts.extensions.get::<Caller>().cloned().ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })?;

    // 2. Host check (HubHosts / anti-DNS-rebinding) and unconditional browser refusal.
    let forwarded = parts
        .extensions
        .get::<access::TrustedProxyForwarded>()
        .is_some();
    if !crate::api::request_origin_allowed(&parts.headers, &parts.uri, forwarded)
        || has_browser_headers(&parts.headers)
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.origin_forbidden",
            "Browser and untrusted-host requests are forbidden on this private proof route.",
        ));
    }

    // 3. Strict operator identity check (configured macOS operator node, registered WG public key,
    //    active explicit grants to both Hub and the resolved signing node). No fallback to any
    //    other caller, including control-plane nodes.
    let (operator_node, team_id) = authorize_proof_operator(state, &caller, &spec).await?;

    // 4. Hard proof expiry window.
    if now_unix > spec.expires_at_unix {
        return Err(ApiError::new(
            StatusCode::GONE,
            PROOF_EXPIRED_CODE,
            "This one-time Conn Server 0.7.7 signing proof has expired.",
        ));
    }

    // 5. Verify detached Ed25519 operator approval signature and fresh timestamp BEFORE validating
    //    request parameters or reading any body bytes. Never log or echo header values, signature,
    //    or public key.
    let approval_timestamp =
        verify_operator_approval(&parts.headers, &spec, &operator_node, &team_id, now_unix)?;

    // 6. Reject caller-supplied query parameters, Idempotency-Key, wrong Content-Type, or
    //    malformed Content-Length BEFORE reading any body bytes.
    if parts.uri.query().is_some() {
        return Err(ApiError::validation(
            "query",
            "No query parameters are permitted on this proof endpoint.",
        ));
    }
    if parts.headers.contains_key(crate::api::idempotency::HEADER) {
        return Err(ApiError::validation(
            "Idempotency-Key",
            "Idempotency-Key is server-owned on this proof endpoint and must not be supplied.",
        ));
    }
    validate_zip_content_type(&parts.headers)?;
    let declared_length = parse_optional_content_length(&parts.headers)?;

    // 7. Early exact Content-Length check before buffering any bytes.
    if let Some(len) = declared_length {
        if len == 0 {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                error_code::ARCHIVE_INVALID,
                "unsigned archive is empty",
            ));
        }
        if len != spec.unsigned_bytes {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                error_code::INPUT_MISMATCH,
                format!(
                    "unsigned proof archive length {len} does not match expected {} bytes",
                    spec.unsigned_bytes
                ),
            ));
        }
    }

    // 8. Bounded read + ZIP magic + exact byte length + constant-time SHA-256 verification before
    //    touching NATS object storage, locks, or `mini`.
    let archive_bytes = read_and_verify_proof_zip(body, &spec, timeouts.transfer).await?;

    // 8b. Re-verify hard proof expiry and approval freshness AFTER reading the body and BEFORE
    //     dispatching so a slow upload cannot outlive either bound.
    let dispatch_now = dispatch_now_unix(now_unix, after_body_now_unix);
    if dispatch_now > spec.expires_at_unix {
        return Err(ApiError::new(
            StatusCode::GONE,
            PROOF_EXPIRED_CODE,
            "This one-time Conn Server 0.7.7 signing proof has expired.",
        ));
    }
    if !timestamp_within_window(approval_timestamp, dispatch_now, spec.expires_at_unix) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            error_code::CALLER_FORBIDDEN,
            "Operator proof approval timestamp expired before dispatch.",
        ));
    }

    // 9. Resolve canonical Hub control-plane caller and enforce durable one-shot Operation guard
    //    alongside the server-owned fixed idempotency key.
    let hub = hub_caller(state).await.map_err(sign_error_to_api)?;
    let expected_sha256 = Sha256Hex::parse(spec.unsigned_sha256).ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "pinned proof digest configuration is invalid",
        )
    })?;
    let release = ApprovedRelease::new(
        spec.target,
        spec.repository,
        spec.version,
        spec.source_commit,
        expected_sha256,
    )
    .and_then(|release| release.with_bundle_id(spec.bundle_id))
    .map_err(sign_error_to_api)?;
    let sign_request =
        SignReleaseRequest::new(release, spec.idempotency_key).map_err(sign_error_to_api)?;

    let key_lock = Key::new(
        ResourceKind::IdempotencyKey,
        format!("{}\0{}", hub.idempotency_scope, spec.idempotency_key),
    );
    if state.locks.held(&key_lock) {
        let operation_id = idb::find(
            &hub.idempotency_scope,
            action::MACOS_APP_SIGN,
            spec.idempotency_key,
        )
        .await
        .ok()
        .flatten()
        .map(|record| record.operation_id);
        let operation_id = match operation_id {
            Some(id) => Some(id),
            None => find_durable_proof_operation(&spec)
                .await
                .ok()
                .flatten()
                .map(|op| op.id),
        };
        return Err(sign_error_to_api(SignError::InProgress {
            operation_id,
            message: "macOS Conn Server signing proof is already in progress".into(),
        }));
    }

    let has_key_record = idb::find(
        &hub.idempotency_scope,
        action::MACOS_APP_SIGN,
        spec.idempotency_key,
    )
    .await
    .map_err(ApiError::from)?
    .is_some();

    if !has_key_record
        && let Some(existing_op) = find_durable_proof_operation(&spec)
            .await
            .map_err(sign_error_to_api)?
    {
        return Err(sign_error_to_api(durable_operation_error(existing_op)));
    }

    sign_release_with_timeouts(
        state,
        &hub,
        sign_request,
        std::io::Cursor::new(archive_bytes),
        timeouts,
    )
    .await
    .map_err(sign_error_to_api)
}

fn dispatch_now_unix(_initial_now_unix: i64, _after_body_now_unix: Option<i64>) -> i64 {
    #[cfg(test)]
    {
        _after_body_now_unix.unwrap_or(_initial_now_unix)
    }
    #[cfg(not(test))]
    {
        Utc::now().timestamp()
    }
}

fn has_browser_headers(headers: &HeaderMap) -> bool {
    headers.contains_key(header::ORIGIN)
        || headers
            .keys()
            .any(|name| name.as_str().starts_with("sec-fetch-"))
}

async fn authorize_proof_operator(
    state: &AppState,
    caller: &Caller,
    spec: &ConnServerProofSpec,
) -> Result<(String, String), ApiError> {
    let refused =
        |message: &str| ApiError::new(StatusCode::FORBIDDEN, error_code::CALLER_FORBIDDEN, message);
    let operator_node = spec
        .operator_node
        .map(str::to_owned)
        .or_else(configured_signing_proof_operator_node)
        .ok_or_else(|| {
            refused(
                "No signing proof operator node is configured (set ORBIT_SIGNING_PROOF_OPERATOR_NODE).",
            )
        })?;
    if caller.node != operator_node || caller.idempotency_scope.is_empty() {
        return Err(refused(
            "Only the approved canonical macOS operator node may invoke this signing proof.",
        ));
    }
    let Some(node) = db::get_node(&operator_node).await? else {
        return Err(refused("Approved operator node is not registered."));
    };
    if node.platform != "macos" {
        return Err(refused("Approved operator node must run macOS."));
    }
    if !node
        .wireguard_public_key
        .as_deref()
        .is_some_and(canonical_wireguard_key)
    {
        return Err(refused(
            "Approved operator node must have a registered canonical WireGuard public key.",
        ));
    }
    let Some(ip) = node
        .wireguard_ip
        .as_deref()
        .and_then(access::canonical_address)
    else {
        return Err(refused(
            "Approved operator node has no canonical WireGuard IP.",
        ));
    };
    let Some(expected) = access::caller(ip).await? else {
        return Err(refused("Approved operator identity could not be verified."));
    };
    if expected.node != caller.node || expected.idempotency_scope != caller.idempotency_scope {
        return Err(refused(
            "Operator identity scope does not match the registered WireGuard node.",
        ));
    }
    let Some(app_state) = access::hub_node(state).await? else {
        return Err(refused("No active Hub node is configured."));
    };
    let signing_target = resolve_signing_node(state)
        .await
        .map_err(|_| refused("No active macOS signing node is configured."))?;
    let has_hub_grant = db::access::has_grant(&operator_node, &app_state).await?;
    let has_signing_grant = db::access::has_grant(&operator_node, &signing_target.node).await?;
    if !has_hub_grant || !has_signing_grant {
        return Err(refused(
            "Approved operator node must hold explicit active grants to both Hub and the signing node.",
        ));
    }
    Ok((operator_node, signing_target.team_id))
}

fn validate_zip_content_type(headers: &HeaderMap) -> Result<(), ApiError> {
    let mut values = headers.get_all(header::CONTENT_TYPE).iter();
    let (Some(first), None) = (values.next(), values.next()) else {
        return Err(ApiError::validation(
            "Content-Type",
            "Expected a single Content-Type: application/zip header.",
        ));
    };
    let Ok(raw) = first.to_str() else {
        return Err(ApiError::validation(
            "Content-Type",
            "Content-Type header must be valid ASCII.",
        ));
    };
    if !raw.trim().eq_ignore_ascii_case("application/zip") {
        return Err(ApiError::validation(
            "Content-Type",
            "Expected Content-Type: application/zip.",
        ));
    }
    Ok(())
}

fn parse_optional_content_length(headers: &HeaderMap) -> Result<Option<u64>, ApiError> {
    let mut values = headers.get_all(header::CONTENT_LENGTH).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(ApiError::validation(
            "Content-Length",
            "Duplicate Content-Length headers are not permitted.",
        ));
    }
    let raw = first.to_str().map_err(|_| {
        ApiError::validation("Content-Length", "Content-Length must be valid ASCII.")
    })?;
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::validation(
            "Content-Length",
            "Content-Length must be a non-negative integer.",
        ));
    }
    let parsed = raw
        .parse::<u64>()
        .map_err(|_| ApiError::validation("Content-Length", "Content-Length is out of range."))?;
    Ok(Some(parsed))
}

fn extract_single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, ()> {
    let mut values = headers.get_all(name).iter();
    let (Some(first), None) = (values.next(), values.next()) else {
        return Err(());
    };
    first.to_str().map_err(|_| ())
}

fn parse_verifying_key(hex_str: &str) -> Result<VerifyingKey, ()> {
    let bytes = HEXLOWER.decode(hex_str.as_bytes()).map_err(|_| ())?;
    let array: [u8; 32] = bytes.try_into().map_err(|_| ())?;
    let key = VerifyingKey::from_bytes(&array).map_err(|_| ())?;
    if key.is_weak() {
        return Err(());
    }
    Ok(key)
}

fn timestamp_within_window(ts: i64, now_unix: i64, expires_at_unix: i64) -> bool {
    let oldest = now_unix.saturating_sub(PROOF_APPROVAL_MAX_AGE_SECS);
    let newest = now_unix.saturating_add(PROOF_APPROVAL_MAX_FUTURE_SKEW_SECS);
    ts >= oldest && ts <= newest && ts <= expires_at_unix
}

fn parse_approval_timestamp(raw: &str, now_unix: i64, expires_at_unix: i64) -> Result<i64, ()> {
    if raw.is_empty()
        || raw.len() > 19
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || (raw.len() > 1 && raw.starts_with('0'))
    {
        return Err(());
    }
    let ts = raw.parse::<i64>().map_err(|_| ())?;
    if !timestamp_within_window(ts, now_unix, expires_at_unix) {
        return Err(());
    }
    Ok(ts)
}

fn parse_approval_signature(raw: &str) -> Result<Signature, ()> {
    if raw.len() != ED25519_SIGNATURE_BASE64_LEN || raw.bytes().any(|b| b.is_ascii_whitespace()) {
        return Err(());
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw)
        .map_err(|_| ())?;
    Signature::from_slice(&decoded).map_err(|_| ())
}

fn verify_operator_approval(
    headers: &HeaderMap,
    spec: &ConnServerProofSpec,
    operator_node: &str,
    team_id: &str,
    now_unix: i64,
) -> Result<i64, ApiError> {
    let refused = || {
        ApiError::new(
            StatusCode::FORBIDDEN,
            error_code::CALLER_FORBIDDEN,
            "Valid detached Ed25519 operator proof approval and fresh timestamp are required.",
        )
    };
    let raw_ts = extract_single_header(headers, PROOF_TIMESTAMP_HEADER).map_err(|()| refused())?;
    let raw_sig = extract_single_header(headers, PROOF_SIGNATURE_HEADER).map_err(|()| refused())?;
    let timestamp =
        parse_approval_timestamp(raw_ts, now_unix, spec.expires_at_unix).map_err(|()| refused())?;
    let signature = parse_approval_signature(raw_sig).map_err(|()| refused())?;
    let verifying_key = parse_verifying_key(spec.public_key_hex).map_err(|()| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "pinned proof verification key is invalid",
        )
    })?;
    let message = canonical_approval_bytes(spec, operator_node, team_id, timestamp);
    verifying_key
        .verify_strict(message.as_bytes(), &signature)
        .map_err(|_| refused())?;
    Ok(timestamp)
}

async fn read_and_verify_proof_zip(
    body: Body,
    spec: &ConnServerProofSpec,
    timeout: Duration,
) -> Result<Vec<u8>, ApiError> {
    let expected_len = spec.unsigned_bytes;
    let initial_cap = usize::try_from(expected_len).unwrap_or(0).min(64 * 1024);
    let read_result = tokio::time::timeout(timeout, async {
        let mut stream = body.into_data_stream();
        let mut buf = Vec::with_capacity(initial_cap);
        let mut hasher = Sha256::new();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|_| {
                ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    error_code::ARCHIVE_INVALID,
                    "unsigned archive upload ended before completion",
                )
            })?;
            let new_len = (buf.len() as u64).saturating_add(chunk.len() as u64);
            if new_len > expected_len {
                return Err(ApiError::new(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    error_code::INPUT_MISMATCH,
                    format!(
                        "unsigned proof archive exceeds expected exact length of {expected_len} bytes"
                    ),
                ));
            }
            hasher.update(&chunk);
            buf.extend_from_slice(&chunk);
        }
        Ok::<_, ApiError>((buf, hasher.finalize()))
    })
    .await;

    let (buf, digest) = match read_result {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "operation.timed_out",
                format!(
                    "timed out reading unsigned proof archive after {}s",
                    timeout.as_secs()
                ),
            ));
        }
    };

    if buf.is_empty() {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::ARCHIVE_INVALID,
            "unsigned archive is empty",
        ));
    }
    if !buf.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::ARCHIVE_INVALID,
            "unsigned archive must be a ZIP file (missing PK local file header)",
        ));
    }
    if buf.len() as u64 != expected_len {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INPUT_MISMATCH,
            format!(
                "unsigned proof archive length {} does not match expected {expected_len} bytes",
                buf.len()
            ),
        ));
    }
    let actual_sha256 = HEXLOWER.encode(&digest);
    if !constant_time_eq(actual_sha256.as_bytes(), spec.unsigned_sha256.as_bytes()) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            error_code::INPUT_MISMATCH,
            format!(
                "unsigned proof archive SHA-256 {actual_sha256} did not match expected {}",
                spec.unsigned_sha256
            ),
        ));
    }
    Ok(buf)
}

async fn find_durable_proof_operation(
    spec: &ConnServerProofSpec,
) -> Result<Option<Operation>, SignError> {
    let policy = spec.target.policy();
    let expected_bytes = i64::try_from(spec.unsigned_bytes)
        .map_err(|_| SignError::Internal("proof byte size exceeds SQLite integer range".into()))?;
    let id: Option<String> = db::sql(
        "SELECT id FROM operations
         WHERE kind = ?1
           AND json_extract(params, '$.policy') = ?2
           AND json_extract(params, '$.repository') = ?3
           AND json_extract(params, '$.release_version') = ?4
           AND json_extract(params, '$.source_commit') = ?5
           AND json_extract(params, '$.input.sha256') = ?6
           AND json_extract(params, '$.input.bytes') = ?7
         ORDER BY rowid DESC
         LIMIT 1",
    )
    .map_err(|err| SignError::Internal(err.to_string()))?
    .bind(action::MACOS_APP_SIGN)
    .bind(policy.id)
    .bind(spec.repository)
    .bind(spec.version)
    .bind(spec.source_commit)
    .bind(spec.unsigned_sha256)
    .bind(expected_bytes)
    .scalar()
    .await
    .map_err(|err| SignError::Internal(err.to_string()))?;

    let Some(id_str) = id else {
        return Ok(None);
    };
    let op_id: Uuid = id_str.parse().map_err(|err| {
        SignError::Internal(format!("stored proof operation id {id_str:?}: {err}"))
    })?;
    db::get_operation(op_id)
        .await
        .map_err(|err| SignError::Internal(err.to_string()))
}

fn durable_operation_error(operation: Operation) -> SignError {
    match operation.status {
        Status::Queued | Status::Running => SignError::InProgress {
            operation_id: Some(operation.id),
            message: format!(
                "macOS release signing operation {} is already in progress",
                operation.id
            ),
        },
        Status::Succeeded => {
            let receipt = operation
                .result
                .as_ref()
                .and_then(|res| res.get("receipt"))
                .and_then(|val| serde_json::from_value::<AppSignReceipt>(val.clone()).ok())
                .map(Box::new);
            SignError::ArtifactNotRetained {
                operation: Box::new(operation),
                receipt,
            }
        }
        Status::Failed | Status::Cancelled => {
            let code = operation
                .error_code
                .as_deref()
                .filter(|code| !code.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if operation.status == Status::Cancelled {
                        orbit_proto::rpc::CANCELLED.to_owned()
                    } else if let Some(msg) = operation.error.as_deref() {
                        [
                            operations::interrupt::RESTORE_CODE,
                            operations::interrupt::CODE,
                        ]
                        .into_iter()
                        .find(|&code| {
                            msg == code
                                || msg
                                    .strip_prefix(code)
                                    .is_some_and(|rest| rest.starts_with(':'))
                        })
                        .unwrap_or(error_code::SIGN_FAILED)
                        .to_owned()
                    } else {
                        error_code::SIGN_FAILED.to_owned()
                    }
                });
            let message = operation.error.clone().unwrap_or_else(|| {
                if operation.status == Status::Cancelled {
                    "macOS release signing was cancelled".to_owned()
                } else {
                    "macOS release signing failed".to_owned()
                }
            });
            SignError::OperationFailed {
                operation: Box::new(operation),
                code,
                message,
            }
        }
    }
}

/// Signs one [`ApprovedRelease`] stream using an explicit Hub control-plane [`Caller`].
///
/// # Errors
/// Returns [`SignError`] on authorization failure, policy/target refusal, invalid or mismatched
/// input, non-reusable idempotency repeat, timeout, or signing failure.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Hub-internal Rust release orchestration entry point; general release signing stays outside the public HTTP router"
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
        reason = "Hub-internal Rust release orchestration entry point; general release signing stays outside the public HTTP router"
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
        reason = "Hub-internal Rust release orchestration entry point; general release signing stays outside the public HTTP router"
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
        reason = "Hub-internal Rust release orchestration entry point; general release signing stays outside the public HTTP router"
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
        reason = "Hub-internal Rust release orchestration entry point; general release signing stays outside the public HTTP router"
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

/// Renders a signing result into a private uncacheable HTTP response using the canonical non-2xx
/// error contract.
///
/// Only a newly signed [`SignedRelease`] returns `200 OK` (`application/zip`). Repeated requests
/// never return `200 OK` JSON: prior failures return their original code and status, running,
/// queued, or busy same-key repeats return `409 operation.in_progress`, and consumed prior
/// successes return `410 macos_signing.artifact_not_retained`.
pub(crate) fn render_signed_response(result: Result<SignedRelease, SignError>) -> Response {
    match result {
        Ok(signed) => {
            let content_len = signed.archive.len().to_string();
            let mut response = (StatusCode::OK, signed.archive).into_response();
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/zip"),
            );
            insert_header(headers, "content-length", &content_len);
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
            private_response(response)
        }
        Err(error) => private_response(sign_error_to_api(error).into_response()),
    }
}

fn render_proof_response(spec: ConnServerProofSpec, signed: SignedRelease) -> Response {
    let mut response = render_signed_response(Ok(signed));
    let headers = response.headers_mut();
    insert_header(headers, "x-orbit-repository", spec.repository);
    insert_header(headers, "x-orbit-release-version", spec.version);
    insert_header(headers, "x-orbit-source-commit", spec.source_commit);
    insert_header(headers, "x-orbit-input-sha256", spec.unsigned_sha256);
    insert_header(
        headers,
        "x-orbit-input-bytes",
        &spec.unsigned_bytes.to_string(),
    );
    response
}

fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    response
}

fn insert_header(headers: &mut HeaderMap, name: &'static str, value: &str) {
    if let Ok(header_value) = HeaderValue::from_str(value) {
        headers.insert(HeaderName::from_static(name), header_value);
    }
}

pub(crate) mod auto;
pub(crate) mod chromium;

#[cfg(test)]
mod tests;
