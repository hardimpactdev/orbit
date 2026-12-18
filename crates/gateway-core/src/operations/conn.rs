//! Held sessions of an Instance's Conn Server: the Operations that issue and revoke them.
//!
//! - `conn.session_hold`: `conn:environment:session` found no held session for its caller, so the Instance's node issues
//!   one that lasts until revoked (`conn.session_issue`). The token comes back sealed to a key this Operation made and
//!   keeps as its secret, so it is plain text only here; it is stored encrypted with `APP_KEY`.
//! - `conn.pairing_revoke`: a consumer's access to a serving node ended, so every session it holds on that node's
//!   Instances is revoked there (`conn.session_revoke`), which closes its sockets at once.
//!
//! The access removal calls [`access_removed`] in its transaction (the sessions turn `revoking` and lose their token) and
//! [`revoke_access`] after it, which waits for the revoke. Ported from Orbit's `conn.session_hold` and
//! `conn.pairing_revoke` (`gw:families/conn_tasks/conn/public/held_session.rs`, `families/conn_tasks/access_revoke.rs`).

use crate::operations::JobError;

use std::time::Duration;

use chrono::Utc;
use futures::{StreamExt as _, future::join_all, stream};
use orbit_proto::{action, seal::SealKey};
use serde_json::{Value, json};
use uuid::Uuid;
use zeroize::Zeroizing;

use super::{JobResult, db_err, instances::instance_key, send_step};
use crate::{
    AppState,
    access::{
        AccessRemovalHook, HookFuture, Revocation, RevokeFailure, RevokeFailureCode as Code,
        RevokeFuture, RevokeTargetKind as Kind,
    },
    db::{self, conn as cdb, instances as idb},
    locks::{Key, ResourceKind},
};

pub const HOLD: &str = "conn.session_hold";
pub const REVOKE: &str = "conn.pairing_revoke";

const HOST_CONN_TIMEOUT: Duration = Duration::from_secs(10);
const HOST_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most a Conn Server answer may hold. Its descriptor, session and client list are small JSON documents.
const HOST_BODY_LIMIT: usize = 1024 * 1024;
const GRANT_TYPE_TOKEN_EXCHANGE: &str = "urn:ietf:params:oauth:grant-type:token-exchange";
const TOKEN_TYPE_BOOTSTRAP: &str = "urn:t3:params:oauth:token-type:environment-bootstrap";
const TOKEN_TYPE_ACCESS: &str = "urn:ietf:params:oauth:token-type:access_token";
const ORBIT_GATEWAY_LABEL: &str = "Orbit Gateway";
const SUBJECT_CLI_SESSION: &str = "cli-session";

/// Lock key serializing held-session issuance and revocation for one `(serving, consumer)` host node edge.
pub fn node_session_key(serving: &str, consumer: &str) -> Key {
    Key::new(
        ResourceKind::Extension("conn_node_session"),
        format!("{serving}:{consumer}"),
    )
}

/// Unique label for a host Node held session (`<consumer> via Orbit <shortid>`).
pub fn node_held_label(consumer: &str) -> String {
    let suffix = Uuid::new_v4().simple().to_string();
    format!("{consumer} via Orbit {}", &suffix[..8])
}

fn host_http_client() -> Result<reqwest::Client, String> {
    orbit_http::hardened_client(HOST_CONNECT_TIMEOUT, HOST_CONN_TIMEOUT)
        .timeout(HOST_CONN_TIMEOUT)
        .build()
        .map_err(|e| format!("failed to build HTTP client: {e}"))
}

fn host_url(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    reqwest::Url::parse_with_params("http://orbit.invalid/", pairs)
        .expect("static base URL parses")
        .query()
        .unwrap_or_default()
        .to_owned()
}

/// Outcome of verifying a host Node's Conn Server registration before storing it.
#[derive(Debug, Clone)]
pub struct VerifiedHostRegistration {
    pub admin_session_expires_at: Option<String>,
    pub prior_gateway_session_ids: Vec<String>,
}

/// Verifies that `url` serves `expected_environment_id` and that `admin_session` is an active admin bearer
/// able to manage client sessions. Also returns earlier `"Orbit Gateway"` CLI session IDs to revoke after commit.
pub async fn verify_host_registration(
    url: &str,
    expected_environment_id: &str,
    admin_session: &str,
) -> Result<VerifiedHostRegistration, JobError> {
    let client = host_http_client().map_err(|e| JobError::coded("conn.host_unreachable", e))?;

    let env_resp = client
        .get(host_url(url, "/.well-known/t3/environment"))
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_unreachable",
                format!("could not reach host Conn Server at {url}: {e}"),
            )
        })?;
    if !env_resp.status().is_success() {
        return Err(JobError::coded(
            "conn.host_invalid",
            format!(
                "host Conn Server descriptor at {url} returned HTTP {}",
                env_resp.status()
            ),
        ));
    }
    let env_body: Value = orbit_http::read_bounded_json(env_resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_invalid",
                format!("invalid Conn Server descriptor JSON: {e}"),
            )
        })?;
    let reported_id = env_body["environmentId"].as_str().ok_or_else(|| {
        JobError::coded(
            "conn.host_invalid",
            "host Conn Server descriptor omitted environmentId",
        )
    })?;
    if reported_id != expected_environment_id {
        return Err(JobError::coded(
            "conn.environment_mismatch",
            format!(
                "host Conn Server reported environmentId {reported_id}, expected {expected_environment_id}"
            ),
        ));
    }

    let session_resp = client
        .get(host_url(url, "/api/auth/session"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(admin_session)
        .send()
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_unreachable",
                format!("could not check admin session at {url}: {e}"),
            )
        })?;
    if !session_resp.status().is_success() {
        return Err(JobError::coded(
            "conn.admin_session_invalid",
            format!(
                "host Conn Server rejected admin session check with HTTP {}",
                session_resp.status()
            ),
        ));
    }
    let session_body: Value = orbit_http::read_bounded_json(session_resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_invalid",
                format!("invalid session JSON from {url}: {e}"),
            )
        })?;
    if session_body["authenticated"].as_bool() != Some(true) {
        return Err(JobError::coded(
            "conn.admin_session_invalid",
            "host Conn Server did not authenticate the supplied admin session",
        ));
    }
    let admin_session_expires_at = session_body["expiresAt"].as_str().map(str::to_owned);

    let clients_resp = client
        .get(host_url(url, "/api/auth/clients"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(admin_session)
        .send()
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_unreachable",
                format!("could not list sessions on {url}: {e}"),
            )
        })?;
    if !clients_resp.status().is_success() {
        return Err(JobError::coded(
            "conn.admin_session_invalid",
            format!(
                "host Conn Server refused /api/auth/clients with HTTP {}",
                clients_resp.status()
            ),
        ));
    }
    let clients: Vec<Value> = orbit_http::read_bounded_json(clients_resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.host_invalid",
                format!("invalid /api/auth/clients JSON from {url}: {e}"),
            )
        })?;
    let prior_gateway_session_ids = clients
        .iter()
        .filter(|entry| {
            entry["current"].as_bool() != Some(true)
                && entry["subject"].as_str() == Some(SUBJECT_CLI_SESSION)
                && entry["client"]["label"].as_str() == Some(ORBIT_GATEWAY_LABEL)
        })
        .filter_map(|entry| entry["sessionId"].as_str().map(str::to_owned))
        .collect();

    Ok(VerifiedHostRegistration {
        admin_session_expires_at,
        prior_gateway_session_ids,
    })
}

/// Revokes earlier `"Orbit Gateway"` sessions on a host Conn Server after a fresh registration succeeds.
pub async fn revoke_prior_gateway_sessions(url: &str, admin_session: &str, session_ids: &[String]) {
    if session_ids.is_empty() {
        return;
    }
    let Ok(client) = host_http_client() else {
        return;
    };
    for session_id in session_ids {
        if let Err(err) = revoke_host_session_id(&client, url, admin_session, session_id).await {
            tracing::warn!(url, session_id, %err, "conn: revoking earlier Orbit Gateway session failed");
        }
    }
}

/// Logs out the Gateway's own admin session on a host Conn Server. Best-effort, and only after every held session is
/// revoked: the admin session is what revokes them.
pub async fn logout_host_admin_session(url: &str, admin_session: &str) {
    let Ok(client) = host_http_client() else {
        return;
    };
    let _ = client
        .post(host_url(url, "/api/auth/logout"))
        .bearer_auth(admin_session)
        .send()
        .await;
}

/// Issues a new `until-revoked` `orbitHeld` bearer session on a host Node's Conn Server over HTTP.
pub async fn issue_host_held_session(
    env: &cdb::NodeEnvironment,
    unique_label: &str,
) -> Result<(Option<String>, Zeroizing<String>), JobError> {
    let client = host_http_client().map_err(|e| JobError::coded("conn.session_failed", e))?;
    let pairing_resp = client
        .post(host_url(&env.url, "/api/auth/pairing-token"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(&env.admin_session)
        .json(&json!({
            "label": unique_label,
            "sessionTtl": "until-revoked",
            "orbitHeld": true,
        }))
        .send()
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.environment_unavailable",
                format!("host Conn Server {} is unreachable: {e}", env.node),
            )
        })?;
    if pairing_resp.status() == reqwest::StatusCode::UNAUTHORIZED
        || pairing_resp.status() == reqwest::StatusCode::FORBIDDEN
    {
        return Err(JobError::coded(
            "conn.admin_session_expired",
            format!(
                "Orbit Gateway's admin session on {} was rejected (HTTP {})",
                env.node,
                pairing_resp.status()
            ),
        ));
    }
    if !pairing_resp.status().is_success() {
        return Err(JobError::coded(
            "conn.session_failed",
            format!(
                "host Conn Server {} failed to issue pairing token (HTTP {})",
                env.node,
                pairing_resp.status()
            ),
        ));
    }
    let pairing_body: Value = orbit_http::read_bounded_json(pairing_resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.session_failed",
                format!("invalid pairing token response from {}: {e}", env.node),
            )
        })?;
    let credential = pairing_body["credential"].as_str().ok_or_else(|| {
        JobError::coded(
            "conn.session_failed",
            format!(
                "host Conn Server {} returned no pairing credential",
                env.node
            ),
        )
    })?;

    let form = form_encode(&[
        ("grant_type", GRANT_TYPE_TOKEN_EXCHANGE),
        ("subject_token", credential),
        ("subject_token_type", TOKEN_TYPE_BOOTSTRAP),
        ("requested_token_type", TOKEN_TYPE_ACCESS),
        ("client_label", unique_label),
    ]);
    let token_resp = client
        .post(host_url(&env.url, "/oauth/token"))
        .header(reqwest::header::ACCEPT, "application/json")
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(form)
        .send()
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.environment_unavailable",
                format!("host Conn Server {} token exchange failed: {e}", env.node),
            )
        })?;
    if !token_resp.status().is_success() {
        return Err(JobError::coded(
            "conn.session_failed",
            format!(
                "host Conn Server {} refused token exchange (HTTP {})",
                env.node,
                token_resp.status()
            ),
        ));
    }
    let token_body: Value = orbit_http::read_bounded_json(token_resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            JobError::coded(
                "conn.session_failed",
                format!("invalid token exchange JSON from {}: {e}", env.node),
            )
        })?;
    let token = Zeroizing::new(
        token_body["access_token"]
            .as_str()
            .ok_or_else(|| {
                JobError::coded(
                    "conn.session_failed",
                    format!("host Conn Server {} returned no access_token", env.node),
                )
            })?
            .to_owned(),
    );

    let session_id = lookup_host_session_id(&client, &env.url, &env.admin_session, unique_label)
        .await
        .unwrap_or(None);
    Ok((session_id, token))
}

/// A failed step against one revocation target: its code for clients, and text for the log only.
#[derive(Debug)]
pub struct TargetError {
    pub code: Code,
    message: String,
}

impl TargetError {
    fn new(code: Code, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// A request that never got an answer: it timed out or never reached the server.
    fn sent(error: &reqwest::Error, message: String) -> Self {
        let code = if error.is_timeout() {
            Code::Timeout
        } else {
            Code::Unreachable
        };
        Self::new(code, message)
    }

    fn db(err: laravel::Error) -> Self {
        Self::new(Code::Internal, db_err(err))
    }
}

impl std::fmt::Display for TargetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<TargetError> for String {
    fn from(error: TargetError) -> Self {
        error.message
    }
}

async fn lookup_host_session_id(
    client: &reqwest::Client,
    url: &str,
    admin_session: &str,
    label: &str,
) -> Result<Option<String>, TargetError> {
    let resp = client
        .get(host_url(url, "/api/auth/clients"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(admin_session)
        .send()
        .await
        .map_err(|e| {
            TargetError::sent(&e, format!("failed to list client sessions at {url}: {e}"))
        })?;
    if !resp.status().is_success() {
        return Err(TargetError::new(
            Code::Rejected,
            format!("/api/auth/clients at {url} returned HTTP {}", resp.status()),
        ));
    }
    let list: Vec<Value> = orbit_http::read_bounded_json(resp, HOST_BODY_LIMIT)
        .await
        .map_err(|e| {
            TargetError::new(
                Code::Rejected,
                format!("invalid /api/auth/clients JSON at {url}: {e}"),
            )
        })?;
    Ok(list
        .iter()
        .find(|entry| entry["client"]["label"].as_str() == Some(label))
        .and_then(|entry| entry["sessionId"].as_str().map(str::to_owned)))
}

async fn revoke_host_session_id(
    client: &reqwest::Client,
    url: &str,
    admin_session: &str,
    session_id: &str,
) -> Result<(), TargetError> {
    let resp = client
        .post(host_url(url, "/api/auth/clients/revoke"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(admin_session)
        .json(&json!({ "sessionId": session_id }))
        .send()
        .await
        .map_err(|e| {
            TargetError::sent(
                &e,
                format!("failed to revoke session {session_id} at {url}: {e}"),
            )
        })?;
    if !resp.status().is_success() {
        return Err(TargetError::new(
            Code::Rejected,
            format!(
                "/api/auth/clients/revoke at {url} returned HTTP {}",
                resp.status()
            ),
        ));
    }
    Ok(())
}

/// Revokes `rows` on `env`'s host Conn Server. The caller holds each row's [`node_session_key`] claim.
///
/// A row is deleted only when the server confirmed its session gone: the revoke succeeded, or the server lists no
/// session under the row's label. Every other row stays `revoking` and the error names what failed, so the caller
/// must not delete those rows or their environment record; a later call retries them.
pub async fn revoke_node_sessions_locked(
    env: &cdb::NodeEnvironment,
    rows: &[cdb::NodeHeld],
) -> Result<(), String> {
    revoke_host_sessions(env, rows).await.map_err(String::from)
}

/// [`revoke_node_sessions_locked`], whose error keeps the first failure's code.
async fn revoke_host_sessions(
    env: &cdb::NodeEnvironment,
    rows: &[cdb::NodeHeld],
) -> Result<(), TargetError> {
    if rows.is_empty() {
        return Ok(());
    }
    let client = host_http_client().map_err(|e| TargetError::new(Code::Internal, e))?;
    let mut deleted = Vec::with_capacity(rows.len());
    let mut errors = Vec::new();
    for row in rows {
        let sid = match &row.session_id {
            Some(sid) => Some(sid.clone()),
            None => match lookup_host_session_id(&client, &env.url, &env.admin_session, &row.label)
                .await
            {
                Ok(found) => found,
                Err(err) => {
                    errors.push(err);
                    continue;
                }
            },
        };
        if let Some(sid) = sid
            && let Err(err) =
                revoke_host_session_id(&client, &env.url, &env.admin_session, &sid).await
        {
            errors.push(err);
            continue;
        }
        deleted.push(row.id);
    }
    if !deleted.is_empty() {
        cdb::delete_node_held(&deleted)
            .await
            .map_err(TargetError::db)?;
    }
    let Some(code) = errors.first().map(|e| e.code) else {
        return Ok(());
    };
    let message = errors
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("; ");
    Err(TargetError::new(code, message))
}

/// Revokes one session just minted on `env`'s server that no row tracks any more: by its id, or else by its unique
/// label. A server that lists no session under the label has none to revoke.
pub async fn revoke_minted_host_session(
    env: &cdb::NodeEnvironment,
    session_id: Option<&str>,
    label: &str,
) -> Result<(), String> {
    let client = host_http_client()?;
    let sid = match session_id {
        Some(sid) => Some(sid.to_owned()),
        None => lookup_host_session_id(&client, &env.url, &env.admin_session, label).await?,
    };
    match sid {
        Some(sid) => Ok(revoke_host_session_id(&client, &env.url, &env.admin_session, &sid).await?),
        None => Ok(()),
    }
}

/// Claims the per-edge lock and revokes any `revoking` host-node held sessions for `(consumer, serving)`.
pub async fn revoke_node_edge(
    state: &AppState,
    consumer: &str,
    serving: &str,
) -> Result<(), TargetError> {
    let _claim = state
        .locks
        .claim([node_session_key(serving, consumer)], None)
        .await
        .expect("an untimed node session claim waits until free");
    let rows = cdb::revoking_node_sessions(consumer, serving)
        .await
        .map_err(TargetError::db)?;
    if rows.is_empty() {
        return Ok(());
    }
    let Some(env) = cdb::node_env(serving).await.map_err(TargetError::db)? else {
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        cdb::delete_node_held(&ids).await.map_err(TargetError::db)?;
        return Ok(());
    };
    revoke_host_sessions(&env, &rows).await
}

/// The label the server shows for a held session: the node that holds it.
pub fn label(consumer: &str) -> String {
    format!("{consumer} via Orbit")
}

/// A new held session's subject, its own on the server.
pub fn subject() -> String {
    format!("orbit-held-{}", Uuid::new_v4().simple())
}

/// Issues the held session and stores its token. A failed issue leaves its subject for revocation.
pub async fn hold(state: AppState, held: i64) -> JobResult {
    let row = cdb::get_held(held)
        .await
        .map_err(db_err)?
        .ok_or("the held session was removed")?;
    // Access removal can mark the row during issuance, but its revoke must wait for the in-flight issue to settle.
    let _claim = state
        .locks
        .claim([instance_key(row.instance_id)], None)
        .await
        .expect("an untimed Instance claim waits until free");
    let row = cdb::get_held(held)
        .await
        .map_err(db_err)?
        .filter(|row| row.status == cdb::status::ISSUING)
        .ok_or_else(|| {
            JobError::coded(
                "node_access.required",
                "the held session was withdrawn before issue",
            )
        })?;
    match issue(&state, &row).await {
        Ok(out) => Ok(out),
        Err(error) => {
            cdb::mark_held_revoking(held, Utc::now())
                .await
                .map_err(db_err)?;
            if let Err(revoke_error) = revoke_instance_step(
                &state,
                row.instance_id,
                &row.consumer,
                "after-failure",
                None,
            )
            .await
            {
                tracing::warn!(held, error = %revoke_error, "conn: revoking a failed hold failed; the next hold retries");
            }
            Err(error)
        }
    }
}

async fn issue(state: &AppState, row: &cdb::Held) -> JobResult {
    let instance = idb::get(row.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", row.instance_id))?;
    // Keep this subject tracked even if access removal marks it revoking while we clear earlier holds.
    revoke_instance_step(
        state,
        row.instance_id,
        &row.consumer,
        "before-issue",
        Some(row.id),
    )
    .await?;
    // The key the token is sealed to lives only in this task: a Gateway restart fails the hold, and the caller holds again.
    let key = SealKey::generate();
    let params = json!({
        "instance_id": row.instance_id,
        "subject": row.subject,
        "label": label(&row.consumer),
        "seal_to": key.public(),
    });
    let out = send_step(
        state,
        &instance.node,
        action::CONN_SESSION_ISSUE,
        "issue",
        params,
    )
    .await?;
    let session_id = out["session_id"]
        .as_str()
        .ok_or_else(|| JobError::coded("conn.session_failed", "the node answered no session"))?;
    let sealed = out["sealed"].as_str().ok_or_else(|| {
        JobError::coded("conn.session_failed", "the node answered no sealed token")
    })?;
    let plain = Zeroizing::new(
        key.open_sealed(sealed)
            .map_err(|e| JobError::coded("conn.session_failed", format_args!("{e}")))?,
    );
    let token: Zeroizing<String> = Zeroizing::new(
        serde_json::from_slice::<Value>(&plain)
            .ok()
            .and_then(|v| v["token"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                JobError::coded("conn.session_failed", "the sealed answer holds no token")
            })?,
    );
    if !cdb::set_held(row.id, session_id, &token, Utc::now())
        .await
        .map_err(db_err)?
    {
        // The consumer's access ended while the server issued it.
        return Err(JobError::coded(
            "node_access.required",
            format_args!(
                "{} lost access to {} while the session was issued",
                row.consumer, instance.node
            ),
        ));
    }
    Ok(json!({"instance_id": row.instance_id, "consumer": row.consumer, "session_id": session_id}))
}

/// Revokes, on the Instance's server, every session of `consumer` that is `revoking`, and forgets them.
/// Each Instance has its own order step in the revoke Operation.
async fn revoke_instance(state: &AppState, instance_id: i64, consumer: &str) -> JobResult {
    let _claim = state
        .locks
        .claim([instance_key(instance_id)], None)
        .await
        .expect("an untimed Instance claim waits until free");
    revoke_instance_step(
        state,
        instance_id,
        consumer,
        &format!("instance-{instance_id}"),
        None,
    )
    .await
}

async fn revoke_instance_step(
    state: &AppState,
    instance_id: i64,
    consumer: &str,
    step: &str,
    except: Option<i64>,
) -> JobResult {
    let mut rows = cdb::revoking(instance_id, consumer)
        .await
        .map_err(internal)?;
    rows.retain(|row| Some(row.id) != except);
    if rows.is_empty() {
        return Ok(json!({"instance_id": instance_id, "revoked": [], "absent": []}));
    }
    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let Some(instance) = idb::get(instance_id).await.map_err(internal)? else {
        // The Instance and its container are gone, and every session with them.
        cdb::delete_held(&ids).await.map_err(internal)?;
        return Ok(json!({"instance_id": instance_id, "revoked": [], "absent": []}));
    };
    let subjects: Vec<&str> = rows.iter().map(|r| r.subject.as_str()).collect();
    let out = send_step(
        state,
        &instance.node,
        action::CONN_SESSION_REVOKE,
        step,
        json!({"instance_id": instance_id, "subjects": subjects}),
    )
    .await?;
    cdb::delete_held(&ids).await.map_err(internal)?;
    Ok(json!({
        "instance_id": instance_id,
        "revoked": out["revoked"],
        "absent": out["absent"],
    }))
}

/// conn.pairing_revoke: every session `consumer` holds on `instances` of `serving` that is `revoking`, revoked there.
/// Answers each Instance's outcome, and each failed Instance with its error.
async fn pairing_revoke(
    state: &AppState,
    consumer: &str,
    instances: &[i64],
) -> (Vec<Value>, Vec<(i64, super::JobError)>) {
    // A server that cannot be reached must not leave the consumer connected on other Instances.
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for (id, result) in join_all(
        instances
            .iter()
            .map(|&id| async move { (id, revoke_instance(state, id, consumer).await) }),
    )
    .await
    {
        match result {
            Ok(result) => results.push(result),
            Err(error) => errors.push((id, error)),
        }
    }
    (results, errors)
}

/// A database failure in an Instance revocation step, coded so its target reports it as the Gateway's own.
fn internal(err: laravel::Error) -> super::JobError {
    super::JobError::coded("internal", db_err(err))
}

/// The client code for an Instance revocation that failed with `error`.
fn instance_failure_code(error: &super::JobError) -> Code {
    match error.code() {
        "operation.timed_out" => Code::Timeout,
        "conn.environment_asleep" | "node.offline" | "node.not_found" => Code::Unreachable,
        "internal" => Code::Internal,
        _ => Code::Rejected,
    }
}

/// In the access removal's transaction: the consumer's sessions on the serving node's Instances turn `revoking` and lose
/// their token, so `conn:environment:session` never hands them out again.
pub async fn access_removed(consumer: &str, serving: &str) -> db::Result<()> {
    if consumer == serving {
        return Ok(());
    }
    cdb::mark_revoking(consumer, serving, Utc::now()).await
}

/// In the transfer's cutover transaction, withdraw sessions whose consumers cannot follow the Instance.
pub async fn transfer_removed(
    instance_id: i64,
    destination: &str,
) -> db::Result<Vec<cdb::Revocation>> {
    let now = Utc::now();
    for (id, consumer) in cdb::open_consumers(instance_id).await? {
        if db::node_removal::claimed(&consumer).await?
            || !crate::access::allows(&consumer, destination).await?
        {
            cdb::mark_held_revoking(id, now).await?;
        }
    }
    cdb::transfer_revocations(instance_id).await
}

/// Revokes a transfer's recorded subjects on a server it holds through the Instance Operation lock.
pub async fn revoke_transfer(
    state: &AppState,
    instance_id: i64,
    node: &str,
    step: &str,
    revocations: &[cdb::Revocation],
) -> Result<(), crate::operations::JobError> {
    for (batch, rows) in revocations.chunks(256).enumerate() {
        let subjects: Vec<_> = rows.iter().map(|r| &r.subject).collect();
        send_step(
            state,
            node,
            action::CONN_SESSION_REVOKE,
            &format!("{step}-{batch}"),
            json!({"instance_id": instance_id, "subjects": subjects}),
        )
        .await?;
    }
    Ok(())
}

/// Retry every pending Conn revoke before the caller records the Instance awake.
/// The caller holds the Instance so this cannot race a hold or transfer.
pub async fn revoke_pending(state: &AppState, instance: &idb::Instance) -> Result<(), String> {
    let rows = cdb::transfer_revocations(instance.id)
        .await
        .map_err(db_err)?;
    for batch in rows.chunks(256) {
        let subjects: Vec<_> = batch.iter().map(|row| &row.subject).collect();
        // A later wake or a resumed Operation can see a different batch of subjects.
        // Use a fresh order ID so an earlier receipt cannot acknowledge those subjects.
        super::send_order(
            state,
            &instance.node,
            action::CONN_SESSION_REVOKE,
            json!({"instance_id": instance.id, "subjects": subjects}),
            Uuid::new_v4().to_string(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let ids: Vec<_> = batch.iter().map(|row| row.id).collect();
        cdb::delete_held(&ids).await.map_err(db_err)?;
    }
    Ok(())
}

/// Recover pending revokes once after interrupted Operations have released their records.
/// A stopped or frozen server leaves its subjects pending for its next wake.
pub async fn retry_revocations_after_restart(state: &AppState) -> db::Result<()> {
    let rows =
        db::sql("SELECT DISTINCT instance_id FROM conn_held_sessions WHERE status = 'revoking'")?
            .select()
            .await?;
    let ids = rows
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<Vec<i64>, _>>()?;
    stream::iter(ids)
        .for_each_concurrent(8, |id| async move {
            let _claim = state
                .locks
                .claim([instance_key(id)], None)
                .await
                .expect("an untimed Instance claim waits until free");
            let result = async {
                if let Some(instance) = idb::get(id).await.map_err(db_err)? {
                    revoke_pending(state, &instance).await?;
                }
                Ok::<(), String>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(instance = id, %error, "retry Conn revocations after restart");
            }
        })
        .await;
    for (consumer, serving) in cdb::revoking_node_edges().await? {
        if let Err(error) = revoke_node_edge(state, &consumer, &serving).await {
            tracing::warn!(consumer, serving, %error, "retry host Conn revocations after restart");
        }
    }
    Ok(())
}

/// After the access removal: revokes the sessions [`access_removed`] marked, on both Instances and host Conn Servers,
/// and waits for them. Nothing to revoke starts no Operation. Answers each target whose revocation failed; running it
/// again revokes what is left.
pub async fn revoke_access(
    state: &AppState,
    consumer: &str,
    serving: &str,
) -> Result<(), Vec<RevokeFailure>> {
    let mut failures = Vec::new();
    if let Err(err) = revoke_node_edge(state, consumer, serving).await {
        tracing::warn!(consumer, serving, error = %orbit_redact::redact_credentials(&err.to_string()), "host Conn revocation failed");
        failures.push(RevokeFailure::new(Kind::ConnHost, serving, None, err.code));
    }
    let instances = match cdb::revoking_instances(consumer, serving).await {
        Ok(instances) => instances,
        Err(err) => {
            db_err(err);
            failures.push(RevokeFailure::new(
                Kind::ConnInstance,
                serving,
                None,
                Code::Internal,
            ));
            return Err(failures);
        }
    };
    if !instances.is_empty() {
        let wait = super::action_timeout(action::CONN_SESSION_REVOKE) + Duration::from_secs(30);
        // An internal Operation of the caller's request (a role removal, a node access change): it never takes
        // the request's Idempotency-Key.
        let recorded = crate::db::idempotency::unkeyed(super::record(
            serving,
            REVOKE,
            json!({"consumer": consumer, "serving": serving}),
        ))
        .await;
        let mut op = match recorded {
            Ok(op) => op,
            Err(err) => {
                db_err(err);
                failures.extend(instances.iter().map(|&id| {
                    RevokeFailure::new(Kind::ConnInstance, serving, Some(id), Code::Internal)
                }));
                return Err(failures);
            }
        };
        let steps = super::Steps {
            operation: op.id,
            sent: Default::default(),
            run: Default::default(),
        };
        let outcome = super::STEPS
            .scope(steps, async {
                tokio::time::timeout(wait, pairing_revoke(state, consumer, &instances)).await
            })
            .await;
        let reported = failures.len();
        let result = match outcome {
            Ok((results, errors)) if errors.is_empty() => {
                Ok(json!({"consumer": consumer, "serving": serving, "instances": results}))
            }
            Ok((_, errors)) => {
                let message = errors
                    .iter()
                    .map(|(_, error)| error.to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                failures.extend(errors.iter().map(|(id, error)| {
                    RevokeFailure::new(
                        Kind::ConnInstance,
                        serving,
                        Some(*id),
                        instance_failure_code(error),
                    )
                }));
                Err(message.into())
            }
            Err(_) => {
                failures.extend(instances.iter().map(|&id| {
                    RevokeFailure::new(Kind::ConnInstance, serving, Some(id), Code::Timeout)
                }));
                Err(format!("Conn revocation exceeded {}s", wait.as_secs()).into())
            }
        };
        super::conclude(&mut op, result);
        let finished = db::finish_operation(&op).await.map_err(db_err);
        // An Operation that ends failed (also cancelled) or cannot record its end fails the revocation, as before:
        // name its Instances if no step failure did.
        if (op.error.is_some() || finished.is_err()) && failures.len() == reported {
            failures.extend(instances.iter().map(|&id| {
                RevokeFailure::new(Kind::ConnInstance, serving, Some(id), Code::Internal)
            }));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

/// Ends the Conn sessions affected by a grant removal or an identity change.
pub struct AccessRemoval;

impl AccessRemovalHook for AccessRemoval {
    fn removed<'a>(&'a self, consumer: &'a str, serving: &'a str) -> HookFuture<'a> {
        Box::pin(access_removed(consumer, serving))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: Revocation<'a>,
    ) -> RevokeFuture<'a> {
        Box::pin(async move {
            let edges = match change {
                Revocation::Grant { serving } => vec![(node.to_owned(), serving.to_owned())],
                Revocation::Identity | Revocation::Removal { .. } => db::transaction(async |_| {
                    let edges = cdb::identity_session_edges(node).await?;
                    for (consumer, serving) in &edges {
                        cdb::mark_revoking(consumer, serving, Utc::now()).await?;
                    }
                    Ok(edges)
                })
                .await
                .map_err(|err| {
                    db_err(err);
                    vec![RevokeFailure::new(
                        Kind::ConnHost,
                        node,
                        None,
                        Code::Internal,
                    )]
                })?,
            };
            // An offline removal cannot reach the node's own Conn Server. Its sessions there are marked revoking, so
            // the Gateway never hands their tokens out again, and their rows go with the node. The node's sessions on
            // other, live servers are still revoked there.
            let edges: Vec<_> = match change {
                Revocation::Removal { offline: true } => edges
                    .into_iter()
                    .filter(|(_, serving)| serving != node)
                    .collect(),
                _ => edges,
            };
            let results = join_all(
                edges
                    .iter()
                    .map(|(consumer, serving)| revoke_access(state, consumer, serving)),
            )
            .await;
            let failures: Vec<_> = results
                .into_iter()
                .filter_map(Result::err)
                .flatten()
                .collect();
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures)
            }
        })
    }
}
