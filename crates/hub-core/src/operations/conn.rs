//! Held sessions of an Instance's Conn Server: the Operations that issue and revoke them.
//!
//! - `conn.session_hold`: `conn:environment:session` found no held session for its caller, so the Instance's node issues
//!   one that lasts until revoked (`conn.session_issue`). The token comes back sealed to a key this Operation made and
//!   keeps as its secret, so it is plain text only here; it is stored encrypted with `APP_KEY`.
//! - `conn.pairing_revoke`: a consumer's access to a serving node ended, so every session it holds on that node's
//!   Instances is revoked there (`conn.session_revoke`), which closes its sockets at once.
//!
//! A host Node's Conn Server issues its held sessions during `conn:environment:session` itself, through the serving
//! node's Orbit Agent (`conn.host_session_issue`, [`issue_host_held_session`]); the Hub revokes them over that
//! server's HTTP API with its registration's admin session.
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

use super::{JobResult, db_err, instances::instance_key, order_id, send_step};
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

/// The node's refusal of a session order for an Instance whose container does not run.
const ENVIRONMENT_ASLEEP: &str = "conn.environment_asleep";

const HOST_CONN_TIMEOUT: Duration = Duration::from_secs(10);
const HOST_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most a Conn Server answer may hold. Its descriptor, session and client list are small JSON documents.
const HOST_BODY_LIMIT: usize = 1024 * 1024;
/// The built-in labels of the admin session an Agent issues for the Hub: today's, and the one before the rename, which an
/// Agent that has not updated yet still issues. A new registration ends the earlier sessions under either.
const REGISTRATION_LABELS: [&str; 2] = ["Orbit Hub", "Orbit Gateway"];
/// Names the label of a deployment that registers under its own, else `ORBIT_GATEWAY_LABEL` does.
const HUB_LABEL_VAR: &str = "ORBIT_HUB_LABEL";
/// The subject Conn Server gives a session its CLI issues without `--subject`, as an Orbit Agent issues the Hub's
/// (`SUBJECT_CLI_SESSION` in Conn Server's `auth.rs`).
const SUBJECT_CLI_SESSION: &str = "cli-issued-session";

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

/// Outcome of verifying a host Node's Conn Server registration before storing it.
#[derive(Debug, Clone)]
pub struct VerifiedHostRegistration {
    pub admin_session_expires_at: Option<String>,
    pub prior_hub_session_ids: Vec<String>,
}

/// Verifies that `url` serves `expected_environment_id` and that `admin_session` is an active admin bearer
/// able to manage client sessions. Also returns the CLI session IDs of earlier registrations to revoke after commit.
pub async fn verify_host_registration(
    url: &str,
    expected_environment_id: &str,
    admin_session: &str,
) -> Result<VerifiedHostRegistration, JobError> {
    let client = host_http_client().map_err(|e| JobError::coded("conn.host_unreachable", e))?;

    let env_resp = client
        .get(host_url(url, "/.well-known/conn/environment"))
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
    let configured = crate::state::hub_var(HUB_LABEL_VAR).ok();
    let prior_hub_session_ids = clients
        .iter()
        .filter(|entry| is_prior_registration(entry, configured.as_deref()))
        .filter_map(|entry| entry["sessionId"].as_str().map(str::to_owned))
        .collect();

    Ok(VerifiedHostRegistration {
        admin_session_expires_at,
        prior_hub_session_ids,
    })
}

/// Whether a listed session is an earlier registration of the Hub, not the one that asks: a CLI session under the
/// `configured` label or a built-in one.
fn is_prior_registration(entry: &Value, configured: Option<&str>) -> bool {
    entry["current"].as_bool() != Some(true)
        && entry["subject"].as_str() == Some(SUBJECT_CLI_SESSION)
        && entry["client"]["label"].as_str().is_some_and(|label| {
            REGISTRATION_LABELS.contains(&label) || (!label.is_empty() && configured == Some(label))
        })
}

/// Revokes earlier registration sessions on a host Conn Server after a fresh registration succeeds.
pub async fn revoke_prior_hub_sessions(url: &str, admin_session: &str, session_ids: &[String]) {
    if session_ids.is_empty() {
        return;
    }
    let Ok(client) = host_http_client() else {
        return;
    };
    for session_id in session_ids {
        if let Err(err) = revoke_host_session_id(&client, url, admin_session, session_id).await {
            tracing::warn!(url, session_id, %err, "conn: revoking earlier Orbit Hub session failed");
        }
    }
}

/// Logs out the Hub's own admin session on a host Conn Server. Best-effort, and only after every held session is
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

/// Codes the serving node's Orbit Agent answers when the registered host Conn Server is not one it can issue on: none
/// installed or usable, another environment, or more than one. Each refuses as `conn.environment_unavailable`.
const HOST_CONN_SERVER_UNUSABLE: [&str; 4] = [
    "conn.host_conn_server_missing",
    "conn.host_conn_server_unavailable",
    "conn.host_conn_server_ambiguous",
    "conn.environment_mismatch",
];

/// Why a host Node held session was not issued.
#[derive(Debug)]
pub struct HostIssueFailure {
    /// `conn.environment_unavailable`, `conn.admin_session_expired` or `conn.session_failed`.
    pub error: JobError,
    /// Whether the outcome is known. A settled failure issued nothing the row cannot revoke, so the row is revoked; an
    /// unsettled one (the order got no receipt) stays `issuing`, and the next read issues again under its subject,
    /// which drops whatever the lost order issued.
    pub settled: bool,
}

impl HostIssueFailure {
    fn settled(code: &str, message: impl std::fmt::Display) -> Self {
        Self {
            error: JobError::coded(code, message),
            settled: true,
        }
    }
}

/// Issues the host Node held session `row` through the serving node's Orbit Agent (`conn.host_session_issue`): its
/// installed Conn Server's CLI issues an `until-revoked` session under the row's subject, its token sealed to a key that
/// lives only in this call. Never mints over the Conn Server's HTTP API.
///
/// First checks that the Hub's admin session can still list (and so revoke) sessions on that server: a session the
/// Hub could not revoke is never issued. Answers the session's id and token.
///
/// # Errors
/// A [`HostIssueFailure`]: `conn.admin_session_expired` when the server refuses the admin session,
/// `conn.environment_unavailable` when the server or its node's Orbit Agent cannot be reached or the node has no usable
/// Conn Server for the environment, and `conn.session_failed` for any other failure to issue.
pub async fn issue_host_held_session(
    state: &AppState,
    env: &cdb::NodeEnvironment,
    row: &cdb::NodeHeld,
) -> Result<(String, Zeroizing<String>), HostIssueFailure> {
    let Some(subject) = row.subject.as_deref() else {
        return Err(HostIssueFailure::settled(
            "conn.session_failed",
            "the held session has no subject",
        ));
    };
    check_host_revocation(env).await?;
    if !state.presence.is_online(&env.node) {
        return Err(HostIssueFailure::settled(
            "conn.environment_unavailable",
            format_args!("the Orbit Agent on {} is offline", env.node),
        ));
    }
    let key = SealKey::generate();
    let params = json!({
        "environment_id": env.environment_id,
        "subject": subject,
        "label": row.label,
        "seal_to": key.public(),
    });
    // A fresh order id per attempt: each attempt seals to its own key, and a journaled answer sealed to an earlier one
    // could not be opened.
    let receipt = super::send_order_receipt(
        state,
        &env.node,
        action::CONN_HOST_SESSION_ISSUE,
        params,
        Uuid::new_v4().to_string(),
    )
    .await
    .map_err(|e| HostIssueFailure {
        error: JobError::coded(
            "conn.environment_unavailable",
            format_args!(
                "no answer from the Orbit Agent on {}: {}",
                env.node,
                e.message()
            ),
        ),
        settled: false,
    })?;
    let out = receipt.into_result().map_err(|e| {
        let code = if HOST_CONN_SERVER_UNUSABLE.contains(&e.code()) {
            "conn.environment_unavailable"
        } else {
            "conn.session_failed"
        };
        // The Orbit Agent's text already names its own code.
        HostIssueFailure {
            error: JobError::from_parts(e.message().to_owned(), Some(code.to_owned()), None),
            settled: true,
        }
    })?;
    open_issued(&key, &out).map_err(|error| HostIssueFailure {
        error,
        settled: true,
    })
}

/// Checks that the Hub's admin session on `env`'s server can list its sessions, as every revocation needs.
async fn check_host_revocation(env: &cdb::NodeEnvironment) -> Result<(), HostIssueFailure> {
    let client =
        host_http_client().map_err(|e| HostIssueFailure::settled("conn.session_failed", e))?;
    let resp = client
        .get(host_url(&env.url, "/api/auth/clients"))
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(&env.admin_session)
        .send()
        .await
        .map_err(|e| {
            HostIssueFailure::settled(
                "conn.environment_unavailable",
                format_args!("host Conn Server {} is unreachable: {e}", env.node),
            )
        })?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(HostIssueFailure::settled(
            "conn.admin_session_expired",
            format_args!(
                "Orbit Hub's admin session on {} was rejected (HTTP {status})",
                env.node
            ),
        ));
    }
    if !status.is_success() {
        return Err(HostIssueFailure::settled(
            "conn.session_failed",
            format_args!(
                "host Conn Server {} could not list its sessions (HTTP {status})",
                env.node
            ),
        ));
    }
    Ok(())
}

/// The session id and plain token of a `{session_id, sealed}` issue answer, opened with `key`.
fn open_issued(key: &SealKey, out: &Value) -> Result<(String, Zeroizing<String>), JobError> {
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
    Ok((session_id.to_owned(), token))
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

/// How a held session is found among a host Conn Server's sessions.
#[derive(Clone, Copy)]
enum Listed<'a> {
    /// By its `orbit-held-<32 hex>` subject: every session under it.
    Subject(&'a str),
    /// By its unique label, for a row issued before subjects were recorded.
    Label(&'a str),
}

impl<'a> Listed<'a> {
    fn of(row: &'a cdb::NodeHeld) -> Self {
        row.subject
            .as_deref()
            .map_or(Self::Label(&row.label), Self::Subject)
    }

    fn matches(self, entry: &Value) -> bool {
        match self {
            Self::Subject(subject) => entry["subject"].as_str() == Some(subject),
            Self::Label(label) => entry["client"]["label"].as_str() == Some(label),
        }
    }
}

/// The ids of the sessions `listed` finds on the host Conn Server at `url`.
async fn lookup_host_session_ids(
    client: &reqwest::Client,
    url: &str,
    admin_session: &str,
    listed: Listed<'_>,
) -> Result<Vec<String>, TargetError> {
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
        .map_err(|_| {
            // The parser's error can quote the answer.
            TargetError::new(
                Code::Rejected,
                format!("/api/auth/clients at {url} answered no session list"),
            )
        })?;
    Ok(list
        .iter()
        .filter(|entry| listed.matches(entry))
        .filter_map(|entry| entry["sessionId"].as_str().map(str::to_owned))
        .collect())
}

/// Revokes the session `session_id` (when known) and every session `listed` finds on `env`'s server. A server that
/// lists none has nothing more to revoke.
async fn revoke_listed(
    client: &reqwest::Client,
    env: &cdb::NodeEnvironment,
    session_id: Option<&str>,
    listed: Listed<'_>,
) -> Result<(), TargetError> {
    // A row whose id is known and that has no subject is revoked by that id alone, as before subjects were recorded.
    let mut ids = match (session_id, listed) {
        (Some(sid), Listed::Label(_)) => vec![sid.to_owned()],
        _ => lookup_host_session_ids(client, &env.url, &env.admin_session, listed).await?,
    };
    if let Some(sid) = session_id
        && !ids.iter().any(|id| id == sid)
    {
        ids.push(sid.to_owned());
    }
    for sid in ids {
        revoke_host_session_id(client, &env.url, &env.admin_session, &sid).await?;
    }
    Ok(())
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
/// session under the row's subject (or, for a row without one, its label). Every other row stays `revoking` and the error names what failed, so the caller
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
        if let Err(err) =
            revoke_listed(&client, env, row.session_id.as_deref(), Listed::of(row)).await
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

/// Revokes one session just issued on `env`'s server that no row tracks any more: `session_id` and anything else under
/// its `subject`.
pub async fn revoke_minted_host_session(
    env: &cdb::NodeEnvironment,
    session_id: &str,
    subject: &str,
) -> Result<(), String> {
    let client = host_http_client()?;
    Ok(revoke_listed(&client, env, Some(session_id), Listed::Subject(subject)).await?)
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
                false,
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
        false,
    )
    .await?;
    // The key the token is sealed to lives only in this task: a Hub restart fails the hold, and the caller holds again.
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
    let (session_id, token) = open_issued(&key, &out)?;
    if !cdb::set_held(row.id, &session_id, &token, Utc::now())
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
/// Each Instance has its own order step in the revoke Operation. With `defer_asleep`, an asleep Instance keeps them
/// pending instead ([`cdb::defer_instance_revocations`]).
async fn revoke_instance(
    state: &AppState,
    instance_id: i64,
    consumer: &str,
    defer_asleep: bool,
) -> JobResult {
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
        defer_asleep,
    )
    .await
}

/// The caller holds the Instance ([`instance_key`]), so a deferral cannot race a change of its recorded power.
async fn revoke_instance_step(
    state: &AppState,
    instance_id: i64,
    consumer: &str,
    step: &str,
    except: Option<i64>,
    defer_asleep: bool,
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
    let defer = async || -> JobResult {
        cdb::defer_instance_revocations(instance_id, &ids, Utc::now())
            .await
            .map_err(internal)?;
        Ok(json!({"instance_id": instance_id, "revoked": [], "absent": [], "deferred": subjects}))
    };
    if defer_asleep && instance.power == idb::power::ASLEEP {
        return defer().await;
    }
    let order = order_id(action::CONN_SESSION_REVOKE, Some(step));
    let sent = send_revoke(state, &instance.node, order, instance_id, &subjects).await;
    let out = match sent {
        // It fell asleep before the Hub recorded so.
        Err(error) if defer_asleep && error.code() == ENVIRONMENT_ASLEEP => return defer().await,
        sent => sent?,
    };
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
    defer_asleep: bool,
) -> (Vec<Value>, Vec<(i64, super::JobError)>) {
    // A server that cannot be reached must not leave the consumer connected on other Instances.
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for (id, result) in
        join_all(instances.iter().map(|&id| async move {
            (id, revoke_instance(state, id, consumer, defer_asleep).await)
        }))
        .await
    {
        match result {
            Ok(result) => results.push(result),
            Err(error) => errors.push((id, error)),
        }
    }
    (results, errors)
}

/// Sends `conn.session_revoke` as order `order`: every revoke on an Instance goes through here. The node's refusal can
/// quote the server it asked, so only its code goes on ([`refused`]); a failure of the Hub's own keeps its text.
async fn send_revoke(
    state: &AppState,
    node: &str,
    order: String,
    instance_id: i64,
    subjects: &[&str],
) -> JobResult {
    super::send_order_receipt(
        state,
        node,
        action::CONN_SESSION_REVOKE,
        json!({"instance_id": instance_id, "subjects": subjects}),
        order,
    )
    .await?
    .into_result()
    .map_err(|error| refused(error.code(), node, instance_id))
}

/// A node's refusal to revoke, in the Hub's own words. A `code` that is not dotted lowercase words is text too.
fn refused(code: &str, node: &str, instance_id: i64) -> JobError {
    let word =
        |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    let code = if code.len() <= 64 && code.contains('.') && code.split('.').all(word) {
        code
    } else {
        orbit_proto::ACTION_FAILED
    };
    JobError::coded(
        code,
        format_args!("{node} did not revoke the Conn sessions on Instance {instance_id}"),
    )
}

/// A database failure in an Instance revocation step, coded so its target reports it as the Hub's own.
fn internal(err: laravel::Error) -> super::JobError {
    super::JobError::coded("internal", db_err(err))
}

/// The client code for an Instance revocation that failed with `error`.
fn instance_failure_code(error: &super::JobError) -> Code {
    match error.code() {
        "operation.timed_out" => Code::Timeout,
        ENVIRONMENT_ASLEEP | "node.offline" | "node.not_found" => Code::Unreachable,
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
        let subjects: Vec<_> = rows.iter().map(|r| r.subject.as_str()).collect();
        let order = order_id(
            action::CONN_SESSION_REVOKE,
            Some(&format!("{step}-{batch}")),
        );
        send_revoke(state, node, order, instance_id, &subjects).await?;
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
        let subjects: Vec<_> = batch.iter().map(|row| row.subject.as_str()).collect();
        // A later wake or a resumed Operation can see a different batch of subjects.
        // Use a fresh order ID so an earlier receipt cannot acknowledge those subjects.
        let order = Uuid::new_v4().to_string();
        send_revoke(state, &instance.node, order, instance.id, &subjects)
            .await
            .map_err(|e| e.to_string())?;
        cdb::delete_revocations(batch).await.map_err(db_err)?;
    }
    Ok(())
}

/// Recover pending revokes once after interrupted Operations have released their records.
/// An Instance recorded asleep keeps its subjects pending for its next wake.
pub async fn retry_revocations_after_restart(state: &AppState) -> db::Result<()> {
    let ids = cdb::instances_with_pending_revocations().await?;
    stream::iter(ids)
        .for_each_concurrent(8, |id| async move {
            let _claim = state
                .locks
                .claim([instance_key(id)], None)
                .await
                .expect("an untimed Instance claim waits until free");
            let result = async {
                if let Some(instance) = idb::get(id).await.map_err(db_err)?
                    && instance.power != idb::power::ASLEEP
                {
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
/// again revokes what is left. With `defer_asleep`, the sessions on an asleep Instance stay pending without the
/// consumer's node and are no failure.
pub async fn revoke_access(
    state: &AppState,
    consumer: &str,
    serving: &str,
    defer_asleep: bool,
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
                tokio::time::timeout(
                    wait,
                    pairing_revoke(state, consumer, &instances, defer_asleep),
                )
                .await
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
            // the Hub never hands their tokens out again, and their rows go with the node. The node's sessions on
            // other, live servers are still revoked there.
            let edges: Vec<_> = match change {
                Revocation::Removal { offline: true } => edges
                    .into_iter()
                    .filter(|(_, serving)| serving != node)
                    .collect(),
                _ => edges,
            };
            // The node's record goes, and its `revoking` rows with it: an asleep Instance's must outlive it.
            let defer_asleep = matches!(change, Revocation::Removal { .. });
            let results =
                join_all(edges.iter().map(|(consumer, serving)| {
                    revoke_access(state, consumer, serving, defer_asleep)
                }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_revoke_keeps_only_a_code_of_the_nodes_answer() {
        for (code, kept) in [
            ("conn.revocation_failed", "conn.revocation_failed"),
            (ENVIRONMENT_ASLEEP, ENVIRONMENT_ASLEEP),
            ("Bearer tok-synthetic", "operation.failed"),
            ("synthetic", "operation.failed"),
            ("conn.", "operation.failed"),
            ("", "operation.failed"),
        ] {
            let error = refused(code, "sabre", 7);
            assert_eq!(error.code(), kept, "{code:?}");
            assert_eq!(
                error.message(),
                format!("{kept}: sabre did not revoke the Conn sessions on Instance 7")
            );
        }
    }

    #[test]
    fn earlier_registrations_count_under_the_configured_and_built_in_labels() {
        let configured = |set: &[(&str, &str)]| {
            crate::state::hub_var_from(HUB_LABEL_VAR, |name| {
                set.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
                    .ok_or(std::env::VarError::NotPresent)
            })
            .ok()
        };
        let hub = ("ORBIT_HUB_LABEL", "Fleet Hub");
        let former = ("ORBIT_GATEWAY_LABEL", "Fleet Gateway");
        for (set, label) in [
            (&[][..], None),
            (&[former][..], Some("Fleet Gateway")),
            (&[former, hub][..], Some("Fleet Hub")),
        ] {
            let configured = configured(set);
            assert_eq!(configured.as_deref(), label);
            let counts = |label: &str, subject: &str, current: bool| {
                let entry =
                    json!({"subject": subject, "current": current, "client": {"label": label}});
                is_prior_registration(&entry, configured.as_deref())
            };
            for other in [
                "Orbit Gateway",
                "Orbit Hub",
                "Fleet Gateway",
                "Fleet Hub",
                "Phone",
                "",
            ] {
                let expected = other.starts_with("Orbit ") || label == Some(other);
                assert_eq!(
                    counts(other, "cli-issued-session", false),
                    expected,
                    "{other:?} under {label:?}"
                );
                assert!(
                    !counts(other, "cli-issued-session", true),
                    "the session that asks"
                );
                for subject in ["one-time-token", "orbit-held-session", "orbit-held-1a2b"] {
                    assert!(!counts(other, subject, false), "{subject}");
                }
            }
        }
        let unlabeled = json!({"subject": "cli-issued-session", "client": {"label": ""}});
        assert!(!is_prior_registration(&unlabeled, Some("")));
    }
}
