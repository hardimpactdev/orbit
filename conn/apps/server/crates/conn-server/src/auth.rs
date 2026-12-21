//! Pairing links, bearer sessions and WebSocket tickets, as Conn clients and Orbit use them for
//! a direct (non-relay) environment. Reference: `apps/server/src/auth/EnvironmentAuth.ts`,
//! `PairingGrantStore.ts`, `SessionStore.ts`.
//!
//! Every credential is a random secret the client holds; the store keeps only its SHA-256
//! hash. Sessions and pairing links persist in `<state-dir>/app.sqlite` (migrating any legacy
//! `auth.json` file once), which the `auth` and `pair` subcommands change while the server runs:
//! every write runs in a SQLite `IMMEDIATE` transaction and bumps `auth_meta.revision`, and
//! readers reload whenever the revision changes. WebSocket tickets (bounded per session and
//! globally) and live connection counts stay in memory.

use std::{
    collections::{HashMap, VecDeque},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use conn_contract::{
    AuthClientMetadata, AuthClientMetadataDeviceType, AuthClientSession, AuthEnvironmentScope,
    AuthPairingLink, from_json,
};
use conn_support::{
    hex::hex,
    hmac::{constant_time_eq, hmac_sha256},
    time::iso_from_ms,
    uuid_v4,
};
use rusqlite::{OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;

use crate::laravel_app::AppHandle;

/// `AuthStandardClientScopes` in `packages/contracts/src/auth.ts`.
pub const STANDARD_SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];
/// Every scope a grant may name (`AuthGrantScope`): the environment scopes but `review:write`,
/// so the standard ones plus `relay:configure`, which no standard client gets.
const GRANT_SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
    "relay:configure",
];
/// Scopes clients from before granular permissions know; `scopes` lists only these.
const LEGACY_SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "terminal:operate",
    "review:write",
    "access:read",
    "access:write",
    "relay:read",
    "relay:write",
];

pub const PAIRING_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
pub const PAIRING_CODE_LENGTH: usize = 12;

const MINUTE_MS: u64 = 60_000;
pub const PAIRING_CODE_TTL_MS: u64 = 5 * MINUTE_MS;
pub const SESSION_TTL_MS: u64 = 30 * 24 * 60 * MINUTE_MS;
pub const TICKET_TTL_MS: u64 = 5 * MINUTE_MS;
/// The longest life a session or pairing link can get: ten years.
pub const MAX_TTL_MS: u64 = 10 * 366 * 24 * 60 * MINUTE_MS;
/// The label of the admin session Orbit's Technician issues for the Orbit Gateway when it registers this server.
pub const ORBIT_GATEWAY_REGISTRATION_LABEL: &str = "Orbit Gateway";

/// The session lifetime that ends only on revoke. Stored as [`MAX_TTL_MS`], so every reader
/// still gets a real `expiresAt`.
pub const UNTIL_REVOKED: &str = "until-revoked";

/// Subjects as `EnvironmentAuth.ts` names them.
pub const SUBJECT_ONE_TIME_TOKEN: &str = "one-time-token";
pub const SUBJECT_CLI_SESSION: &str = "cli-issued-session";
pub const SUBJECT_DESKTOP_BOOTSTRAP: &str = "desktop-bootstrap";
/// Sessions the Orbit Gateway holds for another environment's Node on a host. The Technician
/// issues them with this server's CLI (`auth session issue`); an older server also issued them
/// from an `orbitHeld` pairing code, and a stored one still spends. Such a session acts for that
/// environment's agents: it may name its sender thread, and on `/mcp` it does not require Linked
/// environments to be on.
pub const SUBJECT_ORBIT_HELD: &str = "orbit-held-session";
/// The subject prefix of a session the Orbit Gateway holds on an Orbit instance's server:
/// `orbit-held-<UUID, simple form>`, issued by the Node agent with this server's CLI
/// (`conn.session_issue`), never through pairing.
pub const ORBIT_HELD_INSTANCE_PREFIX: &str = "orbit-held-";
/// Sessions MCP OAuth issues to outside agents and peer links (`MCP_CLIENT_SUBJECT`).
pub const SUBJECT_MCP_CLIENT: &str = "mcp-client";
/// Pairing links bound to one purpose (`AuthPairingLinks.ts`): only the MCP sign-in they were
/// made for may spend them, never a plain pairing.
pub const MCP_APPROVAL_SUBJECT_PREFIX: &str = "mcp-approval:";
/// Historical peer-link codes stay stored and inert.
pub const PEER_LINK_PAIRING_SUBJECT_PREFIX: &str = "mcp-approval:peer-link:";
/// `MCP_CLIENT_SESSION_TTL`: 30 days.
pub const MCP_CLIENT_SESSION_TTL_MS: u64 = 30 * 24 * 60 * MINUTE_MS;
const METHOD_BEARER: &str = "bearer-access-token";

type Hash = [u8; 32];

/// Who a request acts as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub session_id: String,
    pub subject: String,
    pub scopes: Vec<String>,
    pub expires_at_ms: u64,
}

impl Principal {
    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    /// Whether the Orbit Gateway holds this session for another environment's Node, on a host
    /// or an instance ([`is_hub_held_subject`]). Decided by how the session was issued, never
    /// by its label.
    pub fn hub_held(&self) -> bool {
        is_hub_held_subject(&self.subject)
    }
}

/// Whether a session's subject says the Orbit Gateway issued it for another environment's
/// Node. Only trusted issuance sets these subjects: a host's [`SUBJECT_ORBIT_HELD`] and an
/// instance's `orbit-held-<32 hex>` both come through this server's CLI (or, for a host, from
/// a held code an older server stored). An ordinary pairing code a client spends never carries
/// either, and a label is never read.
pub fn is_hub_held_subject(subject: &str) -> bool {
    subject == SUBJECT_ORBIT_HELD
        || subject
            .strip_prefix(ORBIT_HELD_INSTANCE_PREFIX)
            .is_some_and(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
}

/// `ServerAuthDescriptor` for a server paired by one-time code, then bearer tokens. No browser
/// cookie sessions and no DPoP. [`AuthStore::descriptor`] adds the desktop's bootstrap.
pub fn descriptor() -> serde_json::Value {
    descriptor_for("remote-reachable", &["one-time-token"])
}

fn descriptor_for(policy: &str, bootstrap_methods: &[&str]) -> serde_json::Value {
    serde_json::json!({
        "policy": policy,
        "bootstrapMethods": bootstrap_methods,
        "sessionMethods": ["bearer-access-token"],
        "sessionCookieName": "conn_session",
        "serverUpdateScope": "environment:maintain",
    })
}

/// The credential Conn desktop hands its local backend (`DesktopBackendBootstrap`). With a
/// secret, valid tokens rotate every 12 hours (`desktopBootstrapToken.ts`); without one, the
/// token itself works for 24 hours. Either may be exchanged any number of times.
#[derive(Clone)]
pub struct DesktopBootstrap {
    pub token: String,
    pub secret: Option<String>,
    pub expires_at_ms: u64,
    /// Bound to a non-loopback host: one-time codes work too (`remote-reachable`).
    pub remote_reachable: bool,
}

impl std::fmt::Debug for DesktopBootstrap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopBootstrap")
            .field("token", &"<redacted>")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("expires_at_ms", &self.expires_at_ms)
            .field("remote_reachable", &self.remote_reachable)
            .finish()
    }
}

const DESKTOP_TOKEN_WINDOW_MS: u64 = 12 * 60 * MINUTE_MS;
const DESKTOP_TOKEN_TTL_MS: u64 = 24 * 60 * MINUTE_MS;

impl DesktopBootstrap {
    pub fn new(token: String, secret: Option<String>, remote_reachable: bool) -> Self {
        Self {
            token,
            secret,
            expires_at_ms: expires_at(now_ms(), DESKTOP_TOKEN_TTL_MS),
            remote_reachable,
        }
    }

    fn accepts(&self, credential: &str, now: u64) -> bool {
        match &self.secret {
            Some(secret) => {
                let window = now / DESKTOP_TOKEN_WINDOW_MS;
                [window.saturating_sub(1), window, window + 1]
                    .into_iter()
                    .any(|w| {
                        constant_time_eq(desktop_token(secret, w).as_bytes(), credential.as_bytes())
                    })
            }
            None => {
                now < self.expires_at_ms
                    && constant_time_eq(self.token.as_bytes(), credential.as_bytes())
            }
        }
    }
}

/// `deriveToken`: hex HMAC-SHA256 of `t3-desktop-bootstrap:<window>` under the secret.
pub fn desktop_token(secret: &str, window: u64) -> String {
    hex(&hmac_sha256(
        secret.as_bytes(),
        format!("t3-desktop-bootstrap:{window}").as_bytes(),
    ))
}

/// `authScopeResponse`: legacy `scopes` plus the full grant as `permissions`.
pub fn scope_response(scopes: &[String]) -> serde_json::Value {
    serde_json::json!({ "scopes": legacy_scopes(scopes), "permissions": scopes })
}

fn legacy_scopes(scopes: &[String]) -> Vec<&String> {
    scopes
        .iter()
        .filter(|s| LEGACY_SCOPES.contains(&s.as_str()))
        .collect()
}

/// `authScopeRequiredResponse`: the scope a client from before granular permissions knows,
/// plus the exact permission.
pub fn legacy_parent(scope: &str) -> &str {
    match scope {
        "filesystem:read" | "diagnostics:read" => "orchestration:read",
        "settings:write"
        | "providers:manage"
        | "environment:maintain"
        | "preview:operate"
        | "source-control:write"
        | "filesystem:write" => "orchestration:operate",
        "terminal:read" => "terminal:operate",
        "relay:configure" => "relay:write",
        other => other,
    }
}

pub fn is_grant_scope(scope: &str) -> bool {
    GRANT_SCOPES.contains(&scope)
}

/// `AuthClientMetadata`, as stored.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// `desktop`, `mobile`, `tablet`, `bot` or `unknown`.
    #[serde(default = "unknown_device")]
    pub device_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
}

fn unknown_device() -> String {
    "unknown".into()
}

impl ClientInfo {
    /// What a client tells about itself when it pairs: its own label, device type and OS, and
    /// what its user agent shows.
    pub fn from_request(
        label: Option<String>,
        device_type: Option<String>,
        os: Option<String>,
        user_agent: Option<&str>,
        ip_address: Option<String>,
    ) -> Self {
        let ua = user_agent.unwrap_or_default();
        Self {
            label: label.filter(|l| !l.trim().is_empty()),
            ip_address,
            user_agent: user_agent.map(str::to_owned),
            device_type: device_type.unwrap_or_else(|| device_from_user_agent(ua).into()),
            os: os.or_else(|| os_from_user_agent(ua).map(str::to_owned)),
            browser: browser_from_user_agent(ua).map(str::to_owned),
        }
    }

    pub fn bot(label: Option<String>) -> Self {
        Self {
            label,
            device_type: "bot".into(),
            ..Self::default()
        }
    }

    pub fn to_contract(&self) -> AuthClientMetadata {
        AuthClientMetadata {
            label: self.label.clone(),
            ip_address: self.ip_address.clone(),
            user_agent: self.user_agent.clone(),
            device_type: from_json(serde_json::Value::String(self.device_type.clone()))
                .unwrap_or(AuthClientMetadataDeviceType::Unknown),
            os: self.os.clone(),
            browser: self.browser.clone(),
        }
    }
}

fn device_from_user_agent(ua: &str) -> &'static str {
    if ua.is_empty() {
        "unknown"
    } else if ua.contains("iPad") || ua.contains("Tablet") {
        "tablet"
    } else if ua.contains("Mobile") || ua.contains("iPhone") || ua.contains("Android") {
        "mobile"
    } else if ua.contains("bot") || ua.starts_with("curl/") || ua.starts_with("node") {
        "bot"
    } else if ua.starts_with("Mozilla/") {
        "desktop"
    } else {
        "unknown"
    }
}

fn os_from_user_agent(ua: &str) -> Option<&'static str> {
    [
        ("iPhone", "iOS"),
        ("iPad", "iPadOS"),
        ("Android", "Android"),
        ("Mac OS X", "macOS"),
        ("Windows", "Windows"),
        ("CrOS", "ChromeOS"),
        ("Linux", "Linux"),
    ]
    .into_iter()
    .find(|(needle, _)| ua.contains(needle))
    .map(|(_, os)| os)
}

fn browser_from_user_agent(ua: &str) -> Option<&'static str> {
    [
        ("Electron/", "Electron"),
        ("Edg/", "Edge"),
        ("Firefox/", "Firefox"),
        ("Chrome/", "Chrome"),
        ("Safari/", "Safari"),
    ]
    .into_iter()
    .find(|(needle, _)| ua.contains(needle))
    .map(|(_, browser)| browser)
}

#[derive(Clone)]
pub struct IssuedPairingCode {
    pub id: String,
    pub code: String,
    pub label: Option<String>,
    pub scopes: Vec<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

impl std::fmt::Debug for IssuedPairingCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedPairingCode")
            .field("id", &self.id)
            .field("code", &"<redacted>")
            .field("label", &self.label)
            .field("scopes", &self.scopes)
            .field("created_at_ms", &self.created_at_ms)
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

pub struct IssuedSession {
    pub token: String,
    pub principal: Principal,
    pub client: ClientInfo,
}

impl std::fmt::Debug for IssuedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedSession")
            .field("token", &"<redacted>")
            .field("principal", &self.principal)
            .field("client", &self.client)
            .finish()
    }
}

/// Failure checking or loading the backing auth store during authorization.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AuthError {
    #[error("auth store unavailable: {0}")]
    StoreUnavailable(String),
    #[error("websocket ticket capacity limit reached ({0} active tickets)")]
    TicketCapacityReached(usize),
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExchangeError {
    /// Unknown, spent, or expired code.
    InvalidCredential,
    /// The request named a scope that does not exist.
    InvalidScope,
    /// None of the requested scopes is in the grant.
    ScopeNotGranted,
    /// The new session could not be saved; nothing changed.
    Storage,
}

/// Why a pairing code could not approve an MCP sign-in (`ServerAuthMcpApprovalCodeError`).
#[derive(Debug, PartialEq, Eq)]
pub enum McpCodeError {
    UnknownOrUsed,
    InsufficientScope,
    Storage,
}

impl McpCodeError {
    /// The T3 server's words for each reason.
    pub fn message(&self) -> &'static str {
        match self {
            McpCodeError::InsufficientScope => {
                "That pairing code cannot grant this access. It has not been used, so choose an access level it grants, or create a code with the standard scopes."
            }
            McpCodeError::UnknownOrUsed => {
                "That pairing code is unknown, expired, or already used."
            }
            McpCodeError::Storage => "The code could not be checked. Try again.",
        }
    }
}

/// An MCP OAuth client, as `/mcp` sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpClientSession {
    pub session_id: String,
    pub label: String,
    /// `AuthMcpClientAccess`.
    pub access: String,
    pub peer_link: bool,
}

/// `AuthMcpClientAccess` levels.
pub const MCP_ACCESS_LEVELS: &[&str] = &[
    "read-only",
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

pub fn is_mcp_access(level: &str) -> bool {
    MCP_ACCESS_LEVELS.contains(&level)
}

/// `mcpClientScopes`: the scopes an agent session gets for an access level.
pub fn mcp_client_scopes(access: &str) -> Vec<String> {
    let scopes: &[&str] = match access {
        "read-only" => &["orchestration:read"],
        "full-access" => &[
            "orchestration:read",
            "orchestration:operate",
            "settings:write",
            "source-control:write",
        ],
        _ => &["orchestration:read", "orchestration:operate"],
    };
    scopes.iter().map(|s| (*s).to_owned()).collect()
}

/// Why [`AuthStore::extend_session`] refused.
#[derive(Debug, PartialEq, Eq)]
pub enum ExtendError {
    NotFound,
}

/// What a spent MCP sign-in code grants.
#[derive(Debug, PartialEq, Eq)]
pub struct McpGrant {
    pub access: String,
    pub session_ttl_ms: u64,
}

/// A client may not revoke its own session (`current_session_revoke_not_allowed`).
#[derive(Debug, PartialEq, Eq)]
pub struct RevokeCurrentSession;

/// What a pairing link grants.
#[derive(Clone, Debug)]
pub struct PairingRequest {
    pub scopes: Vec<String>,
    pub label: Option<String>,
    pub ttl_ms: u64,
    /// The life of the session the code grants; `None` keeps [`SESSION_TTL_MS`].
    pub session_ttl_ms: Option<u64>,
}

impl PairingRequest {
    pub fn standard(label: Option<String>, ttl_ms: u64) -> Self {
        Self {
            scopes: STANDARD_SCOPES.iter().map(|s| s.to_string()).collect(),
            label,
            ttl_ms,
            session_ttl_ms: None,
        }
    }
}

/// A session issued without pairing (`t3 auth session issue`).
#[derive(Clone, Debug)]
pub struct SessionRequest {
    pub scopes: Vec<String>,
    pub label: Option<String>,
    pub subject: Option<String>,
    pub ttl_ms: u64,
}

/// One change to what `subscribeAuthAccess` shows. Carries ids; readers look up the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccessChange {
    PairingLinkUpserted(String),
    PairingLinkRemoved(String),
    ClientUpserted(String),
    ClientRemoved(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredPairing {
    id: String,
    code_hash: String,
    scopes: Vec<String>,
    subject: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    created_at_ms: u64,
    expires_at_ms: u64,
    /// The life of the session this code grants (`sessionTtl`); none keeps the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_ttl_ms: Option<u64>,
}

impl StoredPairing {
    /// A code made for one MCP sign-in (`mcp-approval:…`), not a pairing link a client shows.
    fn purpose_bound(&self) -> bool {
        self.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredSession {
    id: String,
    token_hash: String,
    subject: String,
    scopes: Vec<String>,
    #[serde(default = "bearer_method")]
    method: String,
    #[serde(default)]
    client: ClientInfo,
    issued_at_ms: u64,
    expires_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_connected_at_ms: Option<u64>,
    /// An MCP client's approved runtime mode (`runtimeModeCeiling`); none for read-only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime_mode_ceiling: Option<String>,
    /// An MCP client session another environment holds as its peer link.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    peer_link: bool,
}

fn bearer_method() -> String {
    METHOD_BEARER.into()
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthFile {
    version: u32,
    sessions: Vec<StoredSession>,
    pairing_links: Vec<StoredPairing>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Ticket {
    session: Hash,
    audience: Option<String>,
    expires_at_ms: u64,
}

const LEGACY_IMPORT_SOURCE: &str = "auth_json";
/// Maximum number of WS ticket keys kept in `AuthStore`'s bounded sweep ring.
const MAX_TRACKED_TICKET_KEYS: usize = 1024;
/// Maximum number of active WS tickets tracked per session so one bearer cannot evict other
/// clients' unexpired tickets.
const MAX_TRACKED_TICKETS_PER_SESSION: usize = 64;

#[derive(Clone, Default)]
struct DbAuthState {
    file: AuthFile,
    revision: i64,
}

/// Bounded in-memory WebSocket ticket store enforcing active expiry pruning, per-session fairness
/// caps, and a global ticket cap.
#[derive(Default)]
struct TicketStore {
    entries: HashMap<Hash, Ticket>,
    /// Insertion-ordered ring `(ticket_hash, session_key, expires_at_ms)`.
    order: VecDeque<(Hash, Hash, u64)>,
}

impl TicketStore {
    fn issue(&mut self, ticket_hash: Hash, ticket: Ticket, now: u64) -> Result<(), AuthError> {
        // 1. Evict expired tickets first.
        self.order.retain(|(key, _, exp)| {
            if *exp <= now {
                self.entries.remove(key);
                false
            } else {
                true
            }
        });
        let session = ticket.session;
        // 2. Enforce per-session cap so one bearer cannot evict other sessions' tickets.
        let mut session_count = self
            .order
            .iter()
            .filter(|(_, sid, _)| *sid == session)
            .count();
        while session_count >= MAX_TRACKED_TICKETS_PER_SESSION {
            if let Some(pos) = self.order.iter().position(|(_, sid, _)| *sid == session)
                && let Some((old_key, _, _)) = self.order.remove(pos)
            {
                self.entries.remove(&old_key);
                session_count -= 1;
            } else {
                break;
            }
        }
        // 3. Enforce global cap fairly: when full of live tickets, evict the issuer's own oldest
        // ticket first; if the issuer holds zero live tickets and all slots hold other sessions'
        // live tickets, decline issuance cleanly instead of evicting another client's live ticket.
        while self.order.len() >= MAX_TRACKED_TICKET_KEYS {
            if let Some(pos) = self.order.iter().position(|(_, sid, _)| *sid == session)
                && let Some((old_key, _, _)) = self.order.remove(pos)
            {
                self.entries.remove(&old_key);
            } else {
                return Err(AuthError::TicketCapacityReached(MAX_TRACKED_TICKET_KEYS));
            }
        }
        let expires_at_ms = ticket.expires_at_ms;
        self.entries.insert(ticket_hash, ticket);
        self.order.push_back((ticket_hash, session, expires_at_ms));
        Ok(())
    }

    fn get(&mut self, ticket_hash: &Hash, now: u64) -> Option<Ticket> {
        match self.entries.get(ticket_hash) {
            Some(ticket) if ticket.expires_at_ms > now => Some(ticket.clone()),
            Some(_) => {
                self.entries.remove(ticket_hash);
                self.order.retain(|(key, _, _)| key != ticket_hash);
                None
            }
            None => None,
        }
    }

    #[cfg(test)]
    fn insert_raw(&mut self, ticket_hash: Hash, ticket: Ticket) {
        let session = ticket.session;
        let expires_at_ms = ticket.expires_at_ms;
        self.entries.insert(ticket_hash, ticket);
        self.order.push_back((ticket_hash, session, expires_at_ms));
    }
}

/// Direct synchronous SQLite handle for `<state-dir>/app.sqlite` auth tables.
struct AuthDb {
    path: PathBuf,
    conn: Mutex<Option<rusqlite::Connection>>,
}

impl AuthDb {
    fn open(path: PathBuf) -> io::Result<Self> {
        let conn = open_sqlite_conn(&path)?;
        Ok(Self {
            path,
            conn: Mutex::new(Some(conn)),
        })
    }

    fn with_conn<R>(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut guard = crate::lock(&self.conn);
        let Some(conn) = guard.as_mut() else {
            return Err(io::Error::other("auth database is shut down"));
        };
        f(conn)
    }

    fn shutdown(&self) {
        let _ = crate::lock(&self.conn).take();
    }

    fn open_or_bootstrap(state_dir: &Path) -> io::Result<Self> {
        let db_path = state_dir.join(crate::laravel_app::APP_DB_FILE);
        if db_path.try_exists()? && fs::metadata(&db_path)?.len() > 0 {
            let db = Self::open(db_path.clone())?;
            let ready = db.with_conn(|conn| {
                has_auth_schema(conn).map_err(|error| {
                    io::Error::other(format!(
                        "cannot inspect auth schema in {}: {error}",
                        db_path.display()
                    ))
                })
            })?;
            if ready {
                crate::laravel_app::tighten_sqlite_sidecar_permissions(&db_path)?;
                return Ok(db);
            }
        }
        bootstrap_app_db(state_dir)?;
        Self::open(db_path)
    }

    fn read_revision(&self) -> io::Result<i64> {
        self.with_conn(|conn| {
            let row: Option<Option<i64>> = conn
                .query_row(
                    "SELECT int_value FROM auth_meta WHERE key = 'revision'",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|error| io::Error::other(format!("cannot read auth revision: {error}")))?;
            Ok(row.flatten().unwrap_or(0))
        })
    }

    /// Reads all auth tables and `auth_meta.revision` inside ONE single SQLite read transaction so
    /// a concurrent write can never pair stale rows with a newer revision.
    fn load_state(&self) -> io::Result<DbAuthState> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction()
                .map_err(|error| io::Error::other(format!("cannot start auth read tx: {error}")))?;
            load_db_state_tx(&tx)
                .map_err(|error| io::Error::other(format!("cannot load auth tables: {error}")))
        })
    }

    /// Runs a non-blocking SQLite WAL checkpoint (`PRAGMA wal_checkpoint(PASSIVE)`) and verifies
    /// that all WAL frames were flushed into `<state-dir>/app.sqlite` before calling `sync_all()`.
    fn durable_checkpoint(&self) -> io::Result<bool> {
        let checkpointed = self.with_conn(|conn| {
            let (busy, log, checkpointed): (i64, i64, i64) = conn
                .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|error| io::Error::other(format!("wal checkpoint failed: {error}")))?;
            Ok(busy == 0 && log >= 0 && checkpointed == log)
        })?;
        if checkpointed {
            fs::File::open(&self.path)?.sync_all()?;
        }
        Ok(checkpointed)
    }
}

#[derive(Clone, Default)]
struct State {
    pairing: HashMap<Hash, StoredPairing>,
    sessions: HashMap<Hash, StoredSession>,
    /// Open sockets per session id.
    connections: HashMap<String, usize>,
    /// When each session last opened a socket, kept in memory so a socket open writes no
    /// file. Holds only ids of live sessions.
    last_connected: HashMap<String, u64>,
    /// Monotonically incremented `auth_meta.revision` last loaded from `app.sqlite`.
    revision: i64,
}

impl State {
    /// Drops what expired. Returns the changes to announce.
    fn purge(&mut self, now: u64) -> Vec<AccessChange> {
        let mut changes = Vec::new();
        self.pairing.retain(|_, grant| {
            let keep = grant.expires_at_ms > now;
            // Approval and peer-link codes are never listed, so their end is not announced.
            if !keep && !grant.purpose_bound() {
                changes.push(AccessChange::PairingLinkRemoved(grant.id.clone()));
            }
            keep
        });
        self.sessions.retain(|_, session| {
            let keep = session.expires_at_ms > now;
            if !keep {
                changes.push(AccessChange::ClientRemoved(session.id.clone()));
            }
            keep
        });
        let sessions = &self.sessions;
        self.last_connected
            .retain(|id, _| sessions.values().any(|s| &s.id == id));
        changes
    }

    fn resolve(&self, token: &str, now: u64) -> Option<(Hash, &StoredSession)> {
        let key = hash(token);
        let session = self.sessions.get(&key)?;
        (session.expires_at_ms > now).then_some((key, session))
    }

    fn session_by_id(&self, id: &str) -> Option<(&Hash, &StoredSession)> {
        self.sessions.iter().find(|(_, s)| s.id == id)
    }
}

pub struct AuthStore {
    state: Mutex<State>,
    write_lock: Mutex<()>,
    desktop: Mutex<Option<DesktopBootstrap>>,
    /// Bounded in-memory WebSocket ticket ring enforcing per-session and global caps.
    tickets: Mutex<TicketStore>,
    /// State directory (`<state-dir>`); `None` keeps everything in memory (tests).
    state_dir: Option<PathBuf>,
    /// Direct synchronous SQLite handle for `<state-dir>/app.sqlite`; `None` for `in_memory()`.
    db: Option<AuthDb>,
    changes: broadcast::Sender<AccessChange>,
}

impl std::fmt::Debug for AuthStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The state holds token hashes and pairing codes.
        f.debug_struct("AuthStore")
            .field("state_dir", &self.state_dir)
            .finish_non_exhaustive()
    }
}

impl AuthStore {
    pub fn in_memory() -> Arc<Self> {
        Arc::new(Self::new(None, None))
    }

    fn new(state_dir: Option<PathBuf>, db: Option<AuthDb>) -> Self {
        Self {
            state: Mutex::default(),
            write_lock: Mutex::default(),
            desktop: Mutex::default(),
            tickets: Mutex::default(),
            state_dir,
            db,
            changes: broadcast::channel(64).0,
        }
    }

    /// Closes the SQLite connection backing this store so subsequent reads and writes fail
    /// closed and SQLite can release `-wal` / `-shm` sidecars during server shutdown.
    pub fn shutdown(&self) {
        if let Some(db) = &self.db {
            db.shutdown();
        }
    }

    /// Opens the auth store backed by `<state-dir>/app.sqlite` using an already-booted
    /// [`AppHandle`]. Runs the safe one-shot legacy import from `<state-dir>/auth.json` if needed
    /// and registers the store in the Laravel container.
    pub fn open_with_app(state_dir: PathBuf, app: AppHandle) -> io::Result<Arc<Self>> {
        let db = AuthDb::open(app.db_path().to_path_buf())?;
        ensure_imported(&state_dir, &db)?;
        let store = Arc::new(Self::new(Some(state_dir), Some(db)));
        {
            let mut state = store.lock();
            store.reload(&mut state)?;
        }
        crate::laravel_app::set_auth_store(&app, Arc::clone(&store));
        Ok(store)
    }

    /// Loads the sessions and pairing links for `path` (either `<state-dir>/auth.json` or
    /// `<state-dir>`), opening `<state-dir>/app.sqlite` directly when its schema is already
    /// migrated or bootstrapping migrations once on a fresh state directory.
    pub fn open(path: PathBuf) -> io::Result<Arc<Self>> {
        let state_dir = if path.file_name().and_then(|n| n.to_str()) == Some("auth.json") {
            path.parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        } else {
            path
        };
        let db = AuthDb::open_or_bootstrap(&state_dir)?;
        ensure_imported(&state_dir, &db)?;
        let store = Arc::new(Self::new(Some(state_dir), Some(db)));
        {
            let mut state = store.lock();
            store.reload(&mut state)?;
        }
        Ok(store)
    }

    /// Accept Conn desktop's bootstrap credential from now on.
    pub fn set_desktop_bootstrap(&self, bootstrap: DesktopBootstrap) {
        *crate::lock(&self.desktop) = Some(bootstrap);
    }

    /// `ServerAuthDescriptor`, as `EnvironmentAuthPolicy` resolves it for how this server started.
    pub fn descriptor(&self) -> serde_json::Value {
        match &*crate::lock(&self.desktop) {
            Some(desktop) if desktop.remote_reachable => {
                descriptor_for("remote-reachable", &["desktop-bootstrap", "one-time-token"])
            }
            Some(_) => descriptor_for("desktop-managed-local", &["desktop-bootstrap"]),
            None => descriptor(),
        }
    }

    fn desktop_accepts(&self, credential: &str) -> bool {
        crate::lock(&self.desktop)
            .as_ref()
            .is_some_and(|d| d.accepts(credential, now_ms()))
    }

    /// Changes to sessions and pairing links, for `subscribeAuthAccess` and open sockets.
    pub fn subscribe(&self) -> broadcast::Receiver<AccessChange> {
        self.changes.subscribe()
    }

    /// A pairing link with the standard client scopes.
    pub fn issue_pairing_code(
        &self,
        label: Option<String>,
        ttl_ms: u64,
    ) -> io::Result<IssuedPairingCode> {
        self.issue_pairing(PairingRequest::standard(label, ttl_ms))
    }

    /// A one-time pairing link. The caller has checked the scopes.
    pub fn issue_pairing(&self, request: PairingRequest) -> io::Result<IssuedPairingCode> {
        self.issue_pairing_as(request, SUBJECT_ONE_TIME_TOKEN)
    }

    /// Stores an Orbit held pairing code ([`SUBJECT_ORBIT_HELD`]) as an older server issued it
    /// over HTTP. This server no longer issues one, but a stored code still spends: tests use
    /// this to keep that historical credential recognized.
    #[cfg(test)]
    pub(crate) fn seed_orbit_held_pairing_for_test(
        &self,
        request: PairingRequest,
    ) -> io::Result<IssuedPairingCode> {
        self.issue_pairing_as(request, SUBJECT_ORBIT_HELD)
    }

    fn issue_pairing_as(
        &self,
        request: PairingRequest,
        subject: &str,
    ) -> io::Result<IssuedPairingCode> {
        let code = pairing_code();
        let now = now_ms();
        let link = StoredPairing {
            id: uuid_v4(),
            code_hash: hex(&hash(&code)),
            scopes: request.scopes,
            subject: subject.into(),
            label: request.label,
            created_at_ms: now,
            expires_at_ms: expires_at(now, request.ttl_ms),
            session_ttl_ms: request.session_ttl_ms,
        };
        let issued = IssuedPairingCode {
            id: link.id.clone(),
            code: code.clone(),
            label: link.label.clone(),
            scopes: link.scopes.clone(),
            created_at_ms: now,
            expires_at_ms: link.expires_at_ms,
        };
        self.write(|state| {
            state.pairing.insert(hash(&code), link.clone());
            ((), vec![AccessChange::PairingLinkUpserted(link.id.clone())])
        })?;
        Ok(issued)
    }

    /// Spends a pairing code for a bearer session. `requested` narrows the grant.
    pub fn exchange(
        &self,
        code: &str,
        requested: Option<&[String]>,
        client: ClientInfo,
    ) -> Result<IssuedSession, ExchangeError> {
        if let Some(requested) = requested
            && requested
                .iter()
                .any(|s| !is_grant_scope(s) && s != "review:write")
        {
            return Err(ExchangeError::InvalidScope);
        }
        if self.desktop_accepts(code.trim()) {
            let scopes = narrow(
                STANDARD_SCOPES.iter().map(|s| s.to_string()).collect(),
                requested,
            );
            if scopes.is_empty() {
                return Err(ExchangeError::ScopeNotGranted);
            }
            let (token, session) = new_session(
                SUBJECT_DESKTOP_BOOTSTRAP.into(),
                scopes,
                client,
                SESSION_TTL_MS,
            );
            let issued = IssuedSession {
                token: token.clone(),
                principal: principal_of(&session),
                client: session.client.clone(),
            };
            let id = session.id.clone();
            // `replaceActiveForSubjectAndMethod`: the desktop holds one session at a time.
            let written = self.write(|state| {
                let mut changes = Vec::new();
                state.sessions.retain(|_, s| {
                    let replaced =
                        s.subject == SUBJECT_DESKTOP_BOOTSTRAP && s.method == session.method;
                    if replaced {
                        changes.push(AccessChange::ClientRemoved(s.id.clone()));
                    }
                    !replaced
                });
                state.sessions.insert(hash(&token), session);
                changes.push(AccessChange::ClientUpserted(id));
                ((), changes)
            });
            return match written {
                Ok(()) => Ok(issued),
                Err(error) => {
                    eprintln!("conn-server: could not save auth state: {error}");
                    Err(ExchangeError::Storage)
                }
            };
        }
        // Codes are case-insensitive, as `PAIRING_TOKEN_PATTERN` is.
        let key = hash(&code.trim().to_ascii_uppercase());
        let now = now_ms();

        let written = self.write(|state| {
            // A purpose-bound code (`mcp-approval:…`) is only for the MCP sign-in it was made for.
            let Some(grant) = state
                .pairing
                .get(&key)
                .filter(|g| !g.subject.starts_with(MCP_APPROVAL_SUBJECT_PREFIX))
            else {
                return (Err(ExchangeError::InvalidCredential), Vec::new());
            };
            let scopes = narrow(grant.scopes.clone(), requested);
            if scopes.is_empty() {
                return (Err(ExchangeError::ScopeNotGranted), Vec::new());
            }
            let Some(grant) = state.pairing.remove(&key) else {
                return (Err(ExchangeError::InvalidCredential), Vec::new());
            };
            let mut client = client;
            if client.label.is_none() {
                client.label = grant.label.clone();
            }
            let ttl_ms = grant.session_ttl_ms.unwrap_or(SESSION_TTL_MS);
            let (token, session) =
                new_session_at(grant.subject.clone(), scopes, client, ttl_ms, now);
            let issued = IssuedSession {
                token: token.clone(),
                principal: principal_of(&session),
                client: session.client.clone(),
            };
            let id = session.id.clone();
            state.sessions.insert(hash(&token), session);
            (
                Ok(issued),
                vec![
                    AccessChange::PairingLinkRemoved(grant.id),
                    AccessChange::ClientUpserted(id),
                ],
            )
        });
        match written {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("conn-server: could not save auth state: {error}");
                Err(ExchangeError::Storage)
            }
        }
    }

    /// A bearer session without pairing, for headless clients (`auth session issue`).
    pub fn issue_session(&self, request: SessionRequest) -> io::Result<IssuedSession> {
        let subject = request
            .subject
            .unwrap_or_else(|| SUBJECT_CLI_SESSION.into());
        let (token, session) = new_session(
            subject,
            request.scopes,
            ClientInfo::bot(request.label),
            request.ttl_ms,
        );
        let issued = IssuedSession {
            token: token.clone(),
            principal: principal_of(&session),
            client: session.client.clone(),
        };
        self.write(|state| {
            let id = session.id.clone();
            state.sessions.insert(hash(&token), session.clone());
            ((), vec![AccessChange::ClientUpserted(id)])
        })?;
        Ok(issued)
    }

    /// Stores a purpose-bound one-time code the way an old `auth.json` holds it,
    /// for tests only: `subject_prefix` is [`PEER_LINK_PAIRING_SUBJECT_PREFIX`] (a historical
    /// peer-link code, which this server no longer issues or accepts) or
    /// [`MCP_APPROVAL_SUBJECT_PREFIX`] (an app approval code). The code carries exactly the
    /// scopes `access` needs.
    #[cfg(test)]
    pub(crate) fn seed_pairing_for_test(
        &self,
        subject_prefix: &str,
        access: &str,
        label: Option<String>,
        session_ttl_ms: Option<u64>,
    ) -> io::Result<IssuedPairingCode> {
        let code = pairing_code();
        let now = now_ms();
        let link = StoredPairing {
            id: uuid_v4(),
            code_hash: hex(&hash(&code)),
            scopes: mcp_client_scopes(access),
            subject: format!("{subject_prefix}{access}"),
            label,
            created_at_ms: now,
            expires_at_ms: expires_at(now, PAIRING_CODE_TTL_MS),
            session_ttl_ms,
        };
        let issued = IssuedPairingCode {
            id: link.id.clone(),
            code: code.clone(),
            label: link.label.clone(),
            scopes: link.scopes.clone(),
            created_at_ms: now,
            expires_at_ms: link.expires_at_ms,
        };
        // Purpose-bound codes stay out of the pairing links clients show
        // (`PairingGrantStore.issue`): no upsert event.
        self.write(|state| {
            state.pairing.insert(hash(&code), link.clone());
            ((), Vec::new())
        })?;
        Ok(issued)
    }

    /// Spends an app approval code for an MCP sign-in at `access` (`consumeMcpApprovalCode`).
    /// Only an approval code for that level works, and only when it carries the access's
    /// scopes. Plan 227 ends standalone pairing: an ordinary pairing code (or an Orbit held
    /// one) signs in no MCP client. A historical peer-link code is inert too. A refused code
    /// stays unspent. Returns what the session gets.
    pub fn consume_mcp_code(&self, code: &str, access: &str) -> Result<McpGrant, McpCodeError> {
        let key = hash(&code.trim().to_ascii_uppercase());
        let allowed = format!("{MCP_APPROVAL_SUBJECT_PREFIX}{access}");
        let required = mcp_client_scopes(access);
        let written = self.write(|state| {
            let Some(grant) = state.pairing.get(&key) else {
                return (Err(McpCodeError::UnknownOrUsed), Vec::new());
            };
            // A stored peer-link code is refused before anything
            // else is said about it, and stays unspent.
            if grant.subject.starts_with(PEER_LINK_PAIRING_SUBJECT_PREFIX) {
                return (Err(McpCodeError::UnknownOrUsed), Vec::new());
            }
            // T3 names a missing scope before a purpose that does not match.
            if !required.iter().all(|s| grant.scopes.contains(s)) {
                return (Err(McpCodeError::InsufficientScope), Vec::new());
            }
            if grant.subject != allowed {
                return (Err(McpCodeError::UnknownOrUsed), Vec::new());
            }
            let Some(grant) = state.pairing.remove(&key) else {
                return (Err(McpCodeError::UnknownOrUsed), Vec::new());
            };
            let outcome = Ok(McpGrant {
                access: access.to_owned(),
                session_ttl_ms: grant.session_ttl_ms.unwrap_or(MCP_CLIENT_SESSION_TTL_MS),
            });
            // `consumeAvailable`: a spent approval or peer-link code is not announced.
            let changes = if grant.purpose_bound() {
                Vec::new()
            } else {
                vec![AccessChange::PairingLinkRemoved(grant.id)]
            };
            (outcome, changes)
        });
        match written {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("conn-server: could not save auth state: {error}");
                Err(McpCodeError::Storage)
            }
        }
    }

    /// A session for an MCP client signed in through OAuth (`issueMcpClientSession`).
    pub fn issue_mcp_client_session(
        &self,
        label: &str,
        access: &str,
        peer_link: bool,
        client: ClientInfo,
        ttl_ms: u64,
    ) -> io::Result<IssuedSession> {
        let mut client = client;
        client.label = Some(label.to_owned());
        client.device_type = "bot".into();
        let (token, mut session) = new_session(
            SUBJECT_MCP_CLIENT.into(),
            mcp_client_scopes(access),
            client,
            ttl_ms,
        );
        session.runtime_mode_ceiling = (access != "read-only").then(|| access.to_owned());
        session.peer_link = peer_link;
        let issued = IssuedSession {
            token: token.clone(),
            principal: principal_of(&session),
            client: session.client.clone(),
        };
        self.write(|state| {
            let id = session.id.clone();
            state.sessions.insert(hash(&token), session.clone());
            ((), vec![AccessChange::ClientUpserted(id)])
        })?;
        Ok(issued)
    }

    #[cfg(test)]
    pub(crate) fn lock_writes_for_test(&self) -> std::sync::MutexGuard<'_, ()> {
        crate::lock(&self.write_lock)
    }

    #[cfg(test)]
    pub(crate) fn exec_sql_for_test(&self, sql: &str) -> rusqlite::Result<()> {
        let db = self.db.as_ref().expect("disk-backed AuthStore");
        let guard = crate::lock(&db.conn);
        let conn = guard.as_ref().expect("open auth SQLite connection");
        conn.execute_batch(sql)
    }

    #[cfg(test)]
    pub(crate) fn tracked_ticket_count(&self) -> usize {
        let tickets = crate::lock(&self.tickets);
        debug_assert_eq!(tickets.entries.len(), tickets.order.len());
        tickets.entries.len()
    }

    #[cfg(test)]
    fn has_ticket_entry(&self, ticket_hash: &Hash) -> bool {
        crate::lock(&self.tickets).entries.contains_key(ticket_hash)
    }

    /// Runs a blocking auth store operation on Tokio's blocking pool so disk I/O
    /// (`auth.json` stat/read/lock/write) never stalls the single-threaded reactor.
    pub async fn blocking<T, F>(self: &Arc<Self>, op: F) -> io::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&AuthStore) -> T + Send + 'static,
    {
        let auth = Arc::clone(self);
        tokio::task::spawn_blocking(move || op(&auth))
            .await
            .map_err(|error| io::Error::other(format!("auth blocking task failed: {error}")))
    }

    /// The MCP client behind a bearer token (`authenticateMcpClient`), or `None` for any other
    /// session. Fails closed with [`AuthError`] when the backing store cannot be refreshed.
    pub fn authenticate_mcp_client(
        &self,
        token: &str,
    ) -> Result<Option<McpClientSession>, AuthError> {
        let now = now_ms();
        let state = self.try_refresh_read()?;
        let Some((_, session)) = state.resolve(token, now) else {
            return Ok(None);
        };
        if session.subject != SUBJECT_MCP_CLIENT || !may_enter(session) {
            return Ok(None);
        }
        let access = if session.scopes.iter().any(|s| s == "orchestration:operate") {
            session
                .runtime_mode_ceiling
                .clone()
                .unwrap_or_else(|| "approval-required".to_owned())
        } else {
            "read-only".to_owned()
        };
        Ok(Some(McpClientSession {
            session_id: session.id.clone(),
            label: session
                .client
                .label
                .clone()
                .unwrap_or_else(|| "MCP client".to_owned()),
            access,
            peer_link: session.peer_link,
        }))
    }

    /// The session behind a bearer token on the native HTTP and WebSocket paths. An MCP client
    /// session is refused here: it is only accepted by `/mcp` (`rejectMcpClientAudience`).
    /// Fails closed with [`AuthError`] when the backing store cannot be refreshed.
    pub fn authenticate_bearer(&self, token: &str) -> Result<Option<Principal>, AuthError> {
        let now = now_ms();
        let state = self.try_refresh_read()?;
        Ok(state
            .resolve(token, now)
            .filter(|(_, s)| native_audience(s) && may_enter(s))
            .map(|(_, s)| principal_of(s)))
    }

    /// A short-lived ticket for a WebSocket upgrade, which cannot carry headers.
    /// Fails closed with [`AuthError`] when the backing store or ticket cache fails.
    pub fn issue_ticket(
        &self,
        bearer_token: &str,
        audience: Option<&str>,
    ) -> Result<Option<(String, u64)>, AuthError> {
        self.issue_ticket_with_ttl(bearer_token, audience, TICKET_TTL_MS)
    }

    fn issue_ticket_with_ttl(
        &self,
        bearer_token: &str,
        audience: Option<&str>,
        ttl_ms: u64,
    ) -> Result<Option<(String, u64)>, AuthError> {
        let now = now_ms();
        let state = self.try_refresh_read()?;
        let Some((session, _)) = state
            .resolve(bearer_token, now)
            .filter(|(_, s)| native_audience(s) && may_enter(s))
        else {
            return Ok(None);
        };
        drop(state);
        let ticket_str = random_hex(32);
        let expires_at_ms = expires_at(now, ttl_ms);
        let ticket_hash = hash(&ticket_str);
        let ticket = Ticket {
            session,
            audience: audience.map(str::to_owned),
            expires_at_ms,
        };
        crate::lock(&self.tickets).issue(ticket_hash, ticket, now)?;
        Ok(Some((ticket_str, expires_at_ms)))
    }

    /// The session behind a ticket. A ticket minted for one route (`rpc`, `media`) is
    /// refused on another; an unbound ticket from the bare path works on both.
    /// Tickets are multi-use within their 5-minute TTL.
    /// Fails closed with [`AuthError`] when the backing store cannot be refreshed.
    pub fn authenticate_ticket(
        &self,
        ticket: &str,
        route: &str,
    ) -> Result<Option<Principal>, AuthError> {
        let now = now_ms();
        let ticket_hash = hash(ticket);
        let Some(ticket) = crate::lock(&self.tickets).get(&ticket_hash, now) else {
            return Ok(None);
        };
        if ticket.audience.as_deref().is_some_and(|aud| aud != route) {
            return Ok(None);
        }
        let state = self.try_refresh_read()?;
        Ok(state
            .sessions
            .get(&ticket.session)
            .filter(|s| s.expires_at_ms > now && native_audience(s) && may_enter(s))
            .map(principal_of))
    }

    /// Whether a session is still live. Open sockets close when this turns false.
    /// Fails closed with [`AuthError`] when the backing store cannot be refreshed.
    pub fn session_active(&self, session_id: &str) -> Result<bool, AuthError> {
        let now = now_ms();
        let state = self.try_refresh_read()?;
        Ok(state
            .session_by_id(session_id)
            .is_some_and(|(_, s)| s.expires_at_ms > now))
    }

    /// Whether a live session carries `label`. Orbit's Technician issues one labeled
    /// "Orbit Gateway", so this says whether Orbit has registered this server.
    /// Fails closed with [`AuthError`] when the backing store cannot be refreshed.
    pub fn has_session_labeled(&self, label: &str) -> Result<bool, AuthError> {
        let now = now_ms();
        let state = self.try_refresh_read()?;
        Ok(state
            .sessions
            .values()
            .any(|s| s.expires_at_ms > now && s.client.label.as_deref() == Some(label)))
    }

    /// Unspent, unexpired pairing links, oldest first. Purpose-bound codes are not listed
    /// (`EnvironmentAuth.listPairingLinks`).
    pub fn pairing_links(&self) -> Vec<AuthPairingLink> {
        let state = self.refresh_read_best_effort();
        let mut links: Vec<&StoredPairing> = state
            .pairing
            .values()
            .filter(|l| !l.purpose_bound())
            .collect();
        links.sort_by_key(|l| (l.created_at_ms, l.id.clone()));
        links.into_iter().map(pairing_to_contract).collect()
    }

    pub fn pairing_link(&self, id: &str) -> Option<AuthPairingLink> {
        let state = self.refresh_read_best_effort();
        state
            .pairing
            .values()
            .find(|l| l.id == id && !l.purpose_bound())
            .map(pairing_to_contract)
    }

    /// Live client sessions, newest first. `current` marks the caller's own.
    pub fn client_sessions(&self, current: Option<&str>) -> Vec<AuthClientSession> {
        let state = self.refresh_read_best_effort();
        let mut sessions: Vec<&StoredSession> = state.sessions.values().collect();
        sessions.sort_by_key(|s| (std::cmp::Reverse(s.issued_at_ms), s.id.clone()));
        sessions
            .into_iter()
            .map(|s| session_to_contract(s, &state, current))
            .collect()
    }

    pub fn client_session(&self, id: &str, current: Option<&str>) -> Option<AuthClientSession> {
        let state = self.refresh_read_best_effort();
        state
            .session_by_id(id)
            .map(|(_, s)| session_to_contract(s, &state, current))
    }

    pub fn revoke_pairing_link(&self, id: &str) -> io::Result<bool> {
        self.write(|state| {
            let before = state.pairing.len();
            state.pairing.retain(|_, link| link.id != id);
            let revoked = state.pairing.len() != before;
            let changes = if revoked {
                vec![AccessChange::PairingLinkRemoved(id.to_owned())]
            } else {
                Vec::new()
            };
            (revoked, changes)
        })
    }

    /// Revokes one session. A client may not revoke its own (`current`).
    pub fn revoke_session(
        &self,
        current: Option<&str>,
        id: &str,
    ) -> io::Result<Result<bool, RevokeCurrentSession>> {
        if current == Some(id) {
            return Ok(Err(RevokeCurrentSession));
        }
        self.end_session(id).map(Ok)
    }

    /// Ends the session behind `token`, native or MCP (`/api/auth/logout`). Returns its id, or
    /// `None` when the token names no live session.
    pub fn logout(&self, token: &str) -> io::Result<Option<String>> {
        let now = now_ms();
        self.write(|state| {
            let Some((key, session)) = state.resolve(token, now) else {
                return (None, Vec::new());
            };
            let ended = session.id.clone();
            state.sessions.remove(&key);
            (
                Some(ended.clone()),
                vec![AccessChange::ClientRemoved(ended)],
            )
        })
    }

    fn end_session(&self, id: &str) -> io::Result<bool> {
        self.write(|state| {
            let before = state.sessions.len();
            state.sessions.retain(|_, session| session.id != id);
            let revoked = state.sessions.len() != before;
            let changes = if revoked {
                vec![AccessChange::ClientRemoved(id.to_owned())]
            } else {
                Vec::new()
            };
            (revoked, changes)
        })
    }

    /// Extends a session without shortening its lifetime. Returns the new end.
    pub fn extend_session(&self, id: &str, ttl_ms: u64) -> io::Result<Result<u64, ExtendError>> {
        let now = now_ms();
        self.write(|state| {
            let Some(session) = state.sessions.values_mut().find(|s| s.id == id) else {
                return (Err(ExtendError::NotFound), Vec::new());
            };
            session.expires_at_ms = session.expires_at_ms.max(expires_at(now, ttl_ms));
            (
                Ok(session.expires_at_ms),
                vec![AccessChange::ClientUpserted(id.to_owned())],
            )
        })
    }

    /// Revokes every session but `current`. Returns how many.
    pub fn revoke_other_sessions(&self, current: &str) -> io::Result<usize> {
        self.write(|state| {
            let mut removed = Vec::new();
            state.sessions.retain(|_, s| {
                let keep = s.id == current;
                if !keep {
                    removed.push(s.id.clone());
                }
                keep
            });
            let count = removed.len();
            let changes = removed
                .into_iter()
                .map(AccessChange::ClientRemoved)
                .collect();
            (count, changes)
        })
    }

    /// Marks a socket of `session_id` open until the guard drops. Records the connect time in
    /// memory only: a socket open touches no file.
    pub fn connect(self: &Arc<Self>, session_id: &str) -> ConnectionGuard {
        let mut state = self.lock();
        *state.connections.entry(session_id.to_owned()).or_default() += 1;
        if state.session_by_id(session_id).is_some() {
            state.last_connected.insert(session_id.to_owned(), now_ms());
        }
        drop(state);
        self.announce(vec![AccessChange::ClientUpserted(session_id.to_owned())]);
        ConnectionGuard {
            store: self.clone(),
            session_id: session_id.to_owned(),
        }
    }

    fn disconnect(&self, session_id: &str) {
        let mut state = self.lock();
        if let Some(count) = state.connections.get_mut(session_id) {
            *count -= 1;
            if *count == 0 {
                state.connections.remove(session_id);
            }
        }
        drop(state);
        let _ = self
            .changes
            .send(AccessChange::ClientUpserted(session_id.to_owned()));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        crate::lock(&self.state)
    }

    /// Locks `self.state` after checking whether another process incremented `auth_meta.revision`
    /// in `app.sqlite`. Performs DB reads outside the mutex so I/O never stalls lock-only
    /// operations like `connect`/`disconnect`. Fails closed with [`AuthError`] on DB read error.
    fn try_refresh_read(&self) -> Result<std::sync::MutexGuard<'_, State>, AuthError> {
        let now = now_ms();
        let Some(db) = &self.db else {
            let mut state = self.lock();
            let changes = state.purge(now);
            self.announce(changes);
            return Ok(state);
        };
        let db_revision = db.read_revision().map_err(|error| {
            eprintln!("conn-server: could not read auth revision: {error}");
            AuthError::StoreUnavailable(error.to_string())
        })?;
        let prev_revision = {
            let mut state = self.lock();
            if db_revision == state.revision {
                let changes = state.purge(now);
                self.announce(changes);
                return Ok(state);
            }
            state.revision
        };
        // Revision changed in SQLite: reload atomically without holding `self.state`.
        let loaded = db.load_state().map_err(|error| {
            eprintln!("conn-server: could not read auth tables: {error}");
            AuthError::StoreUnavailable(error.to_string())
        })?;
        let mut state = self.lock();
        if state.revision != prev_revision && state.revision >= loaded.revision {
            // Another write or reload already updated `state` to an equal or newer revision.
            let changes = state.purge(now);
            self.announce(changes);
            return Ok(state);
        }
        let changes = apply_reloaded_at(&mut state, loaded, now);
        self.announce(changes);
        Ok(state)
    }

    /// Best-effort refresh for non-authorization listing helpers (`pairing_links`, `client_sessions`).
    /// Authorization paths must use [`Self::try_refresh_read`] and fail closed on error.
    fn refresh_read_best_effort(&self) -> std::sync::MutexGuard<'_, State> {
        match self.try_refresh_read() {
            Ok(state) => state,
            Err(_) => {
                let mut state = self.lock();
                let changes = state.purge(now_ms());
                self.announce(changes);
                state
            }
        }
    }

    /// Replaces the persistent part of `state` with `app.sqlite`'s content.
    fn reload(&self, state: &mut State) -> io::Result<()> {
        let Some(db) = &self.db else {
            return Ok(());
        };
        let loaded = db.load_state()?;
        replace_persistent_at(state, loaded, now_ms());
        Ok(())
    }

    /// Runs `change` against fresh SQLite state inside ONE atomic `IMMEDIATE` write transaction:
    /// acquires SQLite's write lock BEFORE reading auth tables, applies `change`, writes updated
    /// rows + bumped `auth_meta.revision`, commits, and only then updates in-memory state and
    /// broadcasts [`AccessChange`] events. When the save fails, memory stays as it was.
    fn write<R>(&self, change: impl FnOnce(&mut State) -> (R, Vec<AccessChange>)) -> io::Result<R> {
        let _write_guard = crate::lock(&self.write_lock);
        let now = now_ms();
        let Some(db) = &self.db else {
            let mut state = self.lock();
            let purge_changes = state.purge(now);
            let (result, mutation_changes) = change(&mut state);
            drop(state);
            self.announce(purge_changes);
            self.announce(mutation_changes);
            return Ok(result);
        };

        let (loaded, result, mutation_changes, committed) = db.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|error| {
                    io::Error::other(format!("cannot start auth write tx: {error}"))
                })?;
            let loaded = load_db_state_tx(&tx).map_err(|error| {
                io::Error::other(format!("cannot load auth tables for write: {error}"))
            })?;

            let mut before_state = State::default();
            replace_persistent_at(&mut before_state, loaded.clone(), now);
            let mut next = before_state.clone();
            let (result, mutation_changes) = change(&mut next);
            // Saved whenever the stored records changed, announced or not: a spent
            // approval or peer-link code announces nothing but must not come back in
            // another process.
            let persisted_changed = !mutation_changes.is_empty()
                || next.pairing != before_state.pairing
                || next.sessions != before_state.sessions;

            if !persisted_changed {
                drop(tx);
                Ok((loaded, result, Vec::new(), None))
            } else {
                let mut after_snapshot = snapshot_from_state(&next);
                let new_rev = persist_db_state_tx(&tx, &after_snapshot).map_err(|error| {
                    io::Error::other(format!("cannot persist auth tables: {error}"))
                })?;
                tx.commit().map_err(|error| {
                    io::Error::other(format!("cannot commit auth tables: {error}"))
                })?;
                after_snapshot.revision = new_rev;
                Ok((loaded, result, mutation_changes, Some(after_snapshot)))
            }
        })?;

        // Update in-memory cache and broadcast strictly AFTER SQLite commit (and outside `db.conn`).
        let mut state = self.lock();
        let reload_changes = if loaded.revision != state.revision {
            apply_reloaded_at(&mut state, loaded, now)
        } else {
            state.purge(now)
        };
        if let Some(committed) = committed {
            replace_persistent_at(&mut state, committed, now);
        }
        drop(state);
        self.announce(reload_changes);
        self.announce(mutation_changes);
        Ok(result)
    }

    fn announce(&self, changes: Vec<AccessChange>) {
        for change in changes {
            let _ = self.changes.send(change);
        }
    }
}

/// Keeps a session counted as connected while a socket is open.
pub struct ConnectionGuard {
    store: Arc<AuthStore>,
    session_id: String,
}

impl std::fmt::Debug for ConnectionGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionGuard").finish_non_exhaustive()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.store.disconnect(&self.session_id);
    }
}

fn new_session(
    subject: String,
    scopes: Vec<String>,
    client: ClientInfo,
    ttl_ms: u64,
) -> (String, StoredSession) {
    new_session_at(subject, scopes, client, ttl_ms, now_ms())
}

fn new_session_at(
    subject: String,
    scopes: Vec<String>,
    client: ClientInfo,
    ttl_ms: u64,
    now: u64,
) -> (String, StoredSession) {
    let token = random_hex(32);
    let session = StoredSession {
        id: uuid_v4(),
        token_hash: hex(&hash(&token)),
        subject,
        scopes,
        method: METHOD_BEARER.into(),
        client,
        issued_at_ms: now,
        expires_at_ms: expires_at(now, ttl_ms),
        last_connected_at_ms: None,
        runtime_mode_ceiling: None,
        peer_link: false,
    };
    (token, session)
}

/// The grant, narrowed to the requested scopes it holds.
fn narrow(grant: Vec<String>, requested: Option<&[String]>) -> Vec<String> {
    let Some(requested) = requested else {
        return grant;
    };
    let mut granted: Vec<String> = Vec::new();
    for scope in requested {
        if grant.contains(scope) && !granted.contains(scope) {
            granted.push(scope.clone());
        }
    }
    granted
}

/// The wall clock, which every expiry here reads, as the T3 server's `DateTime.now`. A test
/// moves it forward with [`tests::jump_wall`] to act out a container that was frozen.
fn now_ms() -> u64 {
    let now = conn_support::time::now_ms();
    #[cfg(test)]
    let now = now.saturating_add(tests::WALL_OFFSET_MS.with(std::cell::Cell::get));
    now
}

/// When something made at `now` with `ttl_ms` to live expires. The life is capped at
/// [`MAX_TTL_MS`], so no TTL overflows.
fn expires_at(now: u64, ttl_ms: u64) -> u64 {
    now.saturating_add(ttl_ms.min(MAX_TTL_MS))
}

/// Whether a session may use the native HTTP and WebSocket paths: every session but an MCP
/// client's (`rejectMcpClientAudience` in `EnvironmentAuth.ts`).
fn native_audience(session: &StoredSession) -> bool {
    session.subject != SUBJECT_MCP_CLIENT
}

/// Whether a session may still enter this server on its incoming routes: `/mcp`, the native
/// HTTP routes, WebSocket tickets and upgrades. Plan 227 ends standalone access, so two kinds
/// stay out whatever their scopes or label:
/// - a session an ordinary pairing code granted ([`SUBJECT_ONE_TIME_TOKEN`]);
/// - a stored peer link's MCP session. Calls between environments go through Orbit's held
///   sessions instead.
///
/// Hub held sessions, the desktop's bootstrap session, sessions this server's CLI issued (the
/// Gateway's registration, the agent relay's) and MCP clients that are no link keep their access.
/// `/api/auth/logout` still takes any session, so an old client can end its own.
fn may_enter(session: &StoredSession) -> bool {
    !session.peer_link && session.subject != SUBJECT_ONE_TIME_TOKEN
}

fn principal_of(session: &StoredSession) -> Principal {
    Principal {
        session_id: session.id.clone(),
        subject: session.subject.clone(),
        scopes: session.scopes.clone(),
        expires_at_ms: session.expires_at_ms,
    }
}

fn contract_scopes(scopes: &[&String]) -> Vec<AuthEnvironmentScope> {
    scopes
        .iter()
        .filter_map(|s| from_json(serde_json::Value::String((*s).clone())).ok())
        .collect()
}

/// The full grant. A scope this build does not know is left out, as the client's decode
/// would drop it anyway.
fn permissions(scopes: &[String]) -> Option<Vec<Option<AuthEnvironmentScope>>> {
    Some(
        scopes
            .iter()
            .filter_map(|s| from_json(serde_json::Value::String(s.clone())).ok())
            .map(Some)
            .collect(),
    )
}

fn pairing_to_contract(link: &StoredPairing) -> AuthPairingLink {
    AuthPairingLink {
        id: link.id.clone(),
        scopes: contract_scopes(&legacy_scopes(&link.scopes)),
        permissions: permissions(&link.scopes),
        subject: link.subject.clone(),
        label: link.label.clone(),
        created_at: iso_from_ms(link.created_at_ms),
        expires_at: iso_from_ms(link.expires_at_ms),
        // Only a T3 Connect device's request makes a link with one; this server refuses
        // DPoP, so it serves no T3 Connect device.
        connect_device_request: None,
    }
}

fn session_to_contract(
    session: &StoredSession,
    state: &State,
    current: Option<&str>,
) -> AuthClientSession {
    let last_connected_at_ms = state
        .last_connected
        .get(&session.id)
        .copied()
        .max(session.last_connected_at_ms);
    AuthClientSession {
        session_id: session.id.clone(),
        subject: session.subject.clone(),
        scopes: contract_scopes(&legacy_scopes(&session.scopes)),
        permissions: permissions(&session.scopes),
        method: from_json(serde_json::Value::String(session.method.clone()))
            .unwrap_or(conn_contract::ServerAuthSessionMethod::BearerAccessToken),
        client: session.client.to_contract(),
        issued_at: iso_from_ms(session.issued_at_ms),
        expires_at: iso_from_ms(session.expires_at_ms),
        last_connected_at: last_connected_at_ms.map(iso_from_ms),
        connected: state.connections.get(&session.id).is_some_and(|n| *n > 0),
        current: current == Some(session.id.as_str()),
    }
}

fn open_sqlite_conn(db_path: &Path) -> io::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(db_path)
        .map_err(|error| io::Error::other(format!("cannot open {}: {error}", db_path.display())))?;
    conn.busy_timeout(Duration::from_secs(5)).map_err(|error| {
        io::Error::other(format!(
            "cannot set busy_timeout on {}: {error}",
            db_path.display()
        ))
    })?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA foreign_keys = ON;
         PRAGMA cache_size = -256;
         PRAGMA mmap_size = 0;",
    )
    .map_err(|error| {
        io::Error::other(format!(
            "cannot configure SQLite pragmas on {}: {error}",
            db_path.display()
        ))
    })?;
    Ok(conn)
}

fn has_auth_schema(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master
         WHERE type = 'table'
           AND name IN (
               'auth_sessions',
               'pairing_links',
               'auth_meta',
               'legacy_imports'
           )",
        [],
        |row| row.get(0),
    )?;
    Ok(count == 4
        && conn.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM pragma_table_info('auth_sessions') WHERE name = 't3_signed')",
            [],
            |row| row.get::<_, bool>(0),
        )?)
}

/// Runs `AppHandle::boot` + `shutdown` once on a fresh state directory to initialize
/// `laravel-app.key`, `app.sqlite` permissions, and Laravel migrations, leaving no background
/// runtime or worker thread behind.
fn bootstrap_app_db(state_dir: &Path) -> io::Result<()> {
    let boot = |dir: PathBuf| -> io::Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| {
                io::Error::other(format!("cannot build auth bootstrap runtime: {error}"))
            })?;
        rt.block_on(async move {
            let app = AppHandle::boot(&dir).await.map_err(|error| {
                io::Error::other(format!("cannot boot auth app.sqlite: {error}"))
            })?;
            app.shutdown().await;
            Ok(())
        })
    };
    let dir = state_dir.to_path_buf();
    if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::scope(|scope| {
            scope
                .spawn(move || boot(dir))
                .join()
                .map_err(|_| io::Error::other("auth bootstrap thread panicked"))?
        })
    } else {
        boot(dir)
    }
}

fn retire_legacy_auth_file(state_dir: &Path) {
    let auth_path = state_dir.join("auth.json");
    match fs::remove_file(&auth_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
}

fn retire_legacy_auth_file_after_checkpoint(state_dir: &Path, db: &AuthDb) {
    let auth_path = state_dir.join("auth.json");
    if !auth_path.try_exists().unwrap_or(false) {
        return;
    }
    match db.durable_checkpoint() {
        Ok(true) => retire_legacy_auth_file(state_dir),
        Ok(false) => {
            eprintln!(
                "conn-server: auth: WAL checkpoint busy; retaining {} for retry on next boot",
                auth_path.display()
            );
        }
        Err(error) => {
            eprintln!(
                "conn-server: auth: WAL checkpoint failed ({error}); retaining {} for retry on next boot",
                auth_path.display()
            );
        }
    }
}

fn ms_to_i64(ms: u64) -> i64 {
    i64::try_from(ms).unwrap_or(i64::MAX)
}

fn i64_to_ms(ms: i64) -> u64 {
    u64::try_from(ms).unwrap_or(0)
}

// Any prior native import is final. Reading the file again could revive revoked credentials.
// An interrupted import may have committed only the digest alongside the native rows.
fn auth_file_imported(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy_imports
                       WHERE source IN (?1, 'auth_json_v2', 'auth_json_native'))
             OR EXISTS(SELECT 1 FROM auth_meta WHERE key GLOB 'auth_json_carry_digest:*')",
        [LEGACY_IMPORT_SOURCE],
        |row| row.get(0),
    )
}

/// Safe one-shot legacy import of `<state-dir>/auth.json` into `app.sqlite`.
fn ensure_imported(state_dir: &Path, db: &AuthDb) -> io::Result<()> {
    let already_imported =
        db.with_conn(|conn| auth_file_imported(conn).map_err(io::Error::other))?;
    let auth_path = state_dir.join("auth.json");
    if already_imported {
        if auth_path.try_exists().unwrap_or(false) {
            let _import_lock = lock_file(&auth_path)?;
            retire_legacy_auth_file_after_checkpoint(state_dir, db);
        }
        return Ok(());
    }

    let _import_lock = lock_file(&auth_path)?;
    let legacy_file = match fs::read(&auth_path) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid auth.json credentials")
        })?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    let imported_at_ms = ms_to_i64(now_ms());
    db.with_conn(|conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| {
                io::Error::other(format!("cannot import legacy auth.json: {error}"))
            })?;
        apply_legacy_import_tx(&tx, legacy_file, imported_at_ms)
            .and_then(|()| tx.commit())
            .map_err(|error| io::Error::other(format!("cannot import legacy auth.json: {error}")))
    })?;

    retire_legacy_auth_file_after_checkpoint(state_dir, db);
    Ok(())
}

fn apply_legacy_import_tx(
    tx: &rusqlite::Transaction<'_>,
    legacy_file: Option<AuthFile>,
    imported_at_ms: i64,
) -> rusqlite::Result<()> {
    if auth_file_imported(tx)? {
        return Ok(());
    }

    if let Some(file) = legacy_file {
        {
            let mut insert_session = tx.prepare(
                    "INSERT OR IGNORE INTO auth_sessions (
                        session_id, token_hash, subject, scopes_json, method,
                        client_label, client_ip_address, client_user_agent,
                        client_device_type, client_os, client_browser,
                        issued_at_ms, expires_at_ms, last_connected_at_ms,
                        runtime_mode_ceiling, peer_link
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
                )?;
            for s in file.sessions {
                let scopes_json = serde_json::to_string(&s.scopes).unwrap_or_else(|_| "[]".into());
                let issued_at_ms = ms_to_i64(s.issued_at_ms);
                let expires_at_ms = ms_to_i64(s.expires_at_ms);
                let last_connected_at_ms = s.last_connected_at_ms.map(ms_to_i64);
                insert_session.execute(params![
                    s.id,
                    s.token_hash,
                    s.subject,
                    scopes_json,
                    s.method,
                    s.client.label,
                    s.client.ip_address,
                    s.client.user_agent,
                    s.client.device_type,
                    s.client.os,
                    s.client.browser,
                    issued_at_ms,
                    expires_at_ms,
                    last_connected_at_ms,
                    s.runtime_mode_ceiling,
                    s.peer_link,
                ])?;
            }
        }
        {
            let mut insert_link = tx.prepare(
                "INSERT OR IGNORE INTO pairing_links (
                        id, code_hash, scopes_json, subject, label,
                        created_at_ms, expires_at_ms, session_ttl_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for l in file.pairing_links {
                let scopes_json = serde_json::to_string(&l.scopes).unwrap_or_else(|_| "[]".into());
                insert_link.execute(params![
                    l.id,
                    l.code_hash,
                    scopes_json,
                    l.subject,
                    l.label,
                    ms_to_i64(l.created_at_ms),
                    ms_to_i64(l.expires_at_ms),
                    l.session_ttl_ms.map(ms_to_i64),
                ])?;
            }
        }
        tx.execute(
            "INSERT INTO auth_meta (key, int_value) VALUES ('revision', 1)
                 ON CONFLICT(key) DO UPDATE SET int_value = COALESCE(int_value, 0) + 1",
            [],
        )?;
    }
    tx.execute(
        "INSERT OR IGNORE INTO legacy_imports (source, imported_at_ms)
             VALUES (?1, ?2)",
        params![LEGACY_IMPORT_SOURCE, imported_at_ms],
    )?;
    Ok(())
}

fn load_db_state_tx(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<DbAuthState> {
    let sessions = {
        let mut stmt = tx.prepare(
            "SELECT session_id, token_hash, subject, scopes_json, method,
                    client_label, client_ip_address, client_user_agent,
                    client_device_type, client_os, client_browser,
                    issued_at_ms, expires_at_ms, last_connected_at_ms,
                    runtime_mode_ceiling, peer_link
             FROM auth_sessions",
        )?;
        let rows = stmt.query_map([], |row| {
            let scopes_json: String = row.get(3)?;
            let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
            Ok(StoredSession {
                id: row.get(0)?,
                token_hash: row.get(1)?,
                subject: row.get(2)?,
                scopes,
                method: row.get(4)?,
                client: ClientInfo {
                    label: row.get(5)?,
                    ip_address: row.get(6)?,
                    user_agent: row.get(7)?,
                    device_type: row.get(8)?,
                    os: row.get(9)?,
                    browser: row.get(10)?,
                },
                issued_at_ms: i64_to_ms(row.get::<_, i64>(11)?),
                expires_at_ms: i64_to_ms(row.get::<_, i64>(12)?),
                last_connected_at_ms: row.get::<_, Option<i64>>(13)?.map(i64_to_ms),
                runtime_mode_ceiling: row.get(14)?,
                peer_link: row.get(15)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let pairing_links = {
        let mut stmt = tx.prepare(
            "SELECT id, code_hash, scopes_json, subject, label,
                    created_at_ms, expires_at_ms, session_ttl_ms
             FROM pairing_links",
        )?;
        let rows = stmt.query_map([], |row| {
            let scopes_json: String = row.get(2)?;
            let scopes: Vec<String> = serde_json::from_str(&scopes_json).unwrap_or_default();
            Ok(StoredPairing {
                id: row.get(0)?,
                code_hash: row.get(1)?,
                scopes,
                subject: row.get(3)?,
                label: row.get(4)?,
                created_at_ms: i64_to_ms(row.get::<_, i64>(5)?),
                expires_at_ms: i64_to_ms(row.get::<_, i64>(6)?),
                session_ttl_ms: row.get::<_, Option<i64>>(7)?.map(i64_to_ms),
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let revision = tx
        .query_row(
            "SELECT COALESCE(int_value, 0) FROM auth_meta WHERE key = 'revision'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(0);
    Ok(DbAuthState {
        file: AuthFile {
            version: 1,
            sessions,
            pairing_links,
        },
        revision,
    })
}

fn snapshot_from_state(state: &State) -> DbAuthState {
    DbAuthState {
        file: AuthFile {
            version: 1,
            sessions: state.sessions.values().cloned().collect(),
            pairing_links: state.pairing.values().cloned().collect(),
        },
        revision: state.revision,
    }
}

fn persist_db_state_tx(
    tx: &rusqlite::Transaction<'_>,
    snapshot: &DbAuthState,
) -> rusqlite::Result<i64> {
    tx.execute("DELETE FROM auth_sessions", [])?;
    {
        let mut insert_session = tx.prepare(
            "INSERT INTO auth_sessions (
                session_id, token_hash, subject, scopes_json, method,
                client_label, client_ip_address, client_user_agent,
                client_device_type, client_os, client_browser,
                issued_at_ms, expires_at_ms, last_connected_at_ms,
                runtime_mode_ceiling, peer_link
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8,
                ?9, ?10, ?11,
                ?12, ?13, ?14,
                ?15, ?16
            )",
        )?;
        for s in &snapshot.file.sessions {
            let scopes_json = serde_json::to_string(&s.scopes).unwrap_or_else(|_| "[]".into());
            insert_session.execute(params![
                s.id,
                s.token_hash,
                s.subject,
                scopes_json,
                s.method,
                s.client.label,
                s.client.ip_address,
                s.client.user_agent,
                s.client.device_type,
                s.client.os,
                s.client.browser,
                ms_to_i64(s.issued_at_ms),
                ms_to_i64(s.expires_at_ms),
                s.last_connected_at_ms.map(ms_to_i64),
                s.runtime_mode_ceiling,
                s.peer_link,
            ])?;
        }
    }

    tx.execute("DELETE FROM pairing_links", [])?;
    {
        let mut insert_link = tx.prepare(
            "INSERT INTO pairing_links (
                id, code_hash, scopes_json, subject, label,
                created_at_ms, expires_at_ms, session_ttl_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for l in &snapshot.file.pairing_links {
            let scopes_json = serde_json::to_string(&l.scopes).unwrap_or_else(|_| "[]".into());
            insert_link.execute(params![
                l.id,
                l.code_hash,
                scopes_json,
                l.subject,
                l.label,
                ms_to_i64(l.created_at_ms),
                ms_to_i64(l.expires_at_ms),
                l.session_ttl_ms.map(ms_to_i64),
            ])?;
        }
    }

    tx.execute(
        "INSERT INTO auth_meta (key, int_value) VALUES ('revision', 1)
         ON CONFLICT(key) DO UPDATE SET int_value = COALESCE(int_value, 0) + 1",
        [],
    )?;
    let new_rev: Option<Option<i64>> = tx
        .query_row(
            "SELECT int_value FROM auth_meta WHERE key = 'revision'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(new_rev.flatten().unwrap_or(1))
}

fn replace_persistent_at(state: &mut State, loaded: DbAuthState, now: u64) {
    state.sessions.clear();
    state.pairing.clear();
    for session in loaded.file.sessions {
        if let Some(hash) = decode_hex(&session.token_hash) {
            state.sessions.insert(hash, session);
        }
    }
    for link in loaded.file.pairing_links {
        if let Some(hash) = decode_hex(&link.code_hash) {
            state.pairing.insert(hash, link);
        }
    }
    state.revision = loaded.revision;
    state.purge(now);
}

fn apply_reloaded_at(state: &mut State, loaded: DbAuthState, now: u64) -> Vec<AccessChange> {
    let before_links: Vec<String> = state.pairing.values().map(|l| l.id.clone()).collect();
    let hidden_before: Vec<String> = state
        .pairing
        .values()
        .filter(|l| l.purpose_bound())
        .map(|l| l.id.clone())
        .collect();
    let before_sessions: Vec<StoredSession> = state.sessions.values().cloned().collect();
    replace_persistent_at(state, loaded, now);
    let mut changes = Vec::new();
    for id in &before_links {
        if !state.pairing.values().any(|l| &l.id == id) {
            changes.push(AccessChange::PairingLinkRemoved(id.clone()));
        }
    }
    // Approval and peer-link codes were never announced, so their end is not either.
    changes.retain(|change| match change {
        AccessChange::PairingLinkRemoved(id) => !hidden_before.contains(id),
        _ => true,
    });
    for link in state.pairing.values() {
        if !before_links.contains(&link.id) && !link.purpose_bound() {
            changes.push(AccessChange::PairingLinkUpserted(link.id.clone()));
        }
    }
    for old in &before_sessions {
        if !state.sessions.values().any(|s| s.id == old.id) {
            changes.push(AccessChange::ClientRemoved(old.id.clone()));
        }
    }
    for session in state.sessions.values() {
        if !before_sessions.contains(session) {
            changes.push(AccessChange::ClientUpserted(session.id.clone()));
        }
    }
    changes
}

/// Holds `<file>.lock` exclusively until dropped, so the server and the CLI never write over
/// each other's change.
fn lock_file(path: &Path) -> io::Result<fs::File> {
    let lock = path.with_extension("lock");
    if let Some(dir) = lock.parent() {
        fs::create_dir_all(dir)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock)?;
    file.lock()?;
    Ok(file)
}

fn hash(secret: &str) -> Hash {
    Sha256::digest(secret.as_bytes()).into()
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    bytes
}

/// `bytes` random bytes as lowercase hex.
pub fn random_hex(bytes: usize) -> String {
    conn_support::hex::random_hex(bytes)
}

/// A pairing code as `PairingGrantStore` makes them: rejection-sampled, no modulo bias.
fn pairing_code() -> String {
    let limit = 256 / PAIRING_CODE_ALPHABET.len() * PAIRING_CODE_ALPHABET.len();
    let mut code = String::with_capacity(PAIRING_CODE_LENGTH);
    while code.len() < PAIRING_CODE_LENGTH {
        for byte in random_bytes::<16>() {
            if usize::from(byte) < limit && code.len() < PAIRING_CODE_LENGTH {
                code.push(
                    PAIRING_CODE_ALPHABET[byte as usize % PAIRING_CODE_ALPHABET.len()] as char,
                );
            }
        }
    }
    code
}

fn decode_hex(text: &str) -> Option<Hash> {
    let mut out = [0u8; 32];
    if text.len() != 64 {
        return None;
    }
    for (i, pair) in text.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(pair).ok()?;
        out[i] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(out)
}

/// Parses a TTL as the TypeScript CLI takes it: `90s`, `5m`, `1h`, `30d`, `15 minutes`.
pub fn parse_ttl_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    if text == UNTIL_REVOKED {
        return Some(MAX_TTL_MS);
    }
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let number: u64 = number.parse().ok()?;
    let unit_ms = match unit.trim() {
        "" | "s" | "sec" | "secs" | "second" | "seconds" => 1000,
        "m" | "min" | "mins" | "minute" | "minutes" => MINUTE_MS,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60 * MINUTE_MS,
        "d" | "day" | "days" => 24 * 60 * MINUTE_MS,
        "w" | "week" | "weeks" => 7 * 24 * 60 * MINUTE_MS,
        _ => return None,
    };
    number.checked_mul(unit_ms).filter(|ms| *ms > 0)
}

/// A request's `sessionTtl`: only [`UNTIL_REVOKED`] is taken.
pub fn parse_session_ttl(text: &str) -> Option<u64> {
    (text == UNTIL_REVOKED).then_some(MAX_TTL_MS)
}

/// Splits `a,b c` into scopes and checks each is a grant scope.
pub fn parse_scopes(text: &str) -> Result<Vec<String>, String> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in text.split([',', ' ']).filter(|s| !s.is_empty()) {
        if !is_grant_scope(scope) {
            return Err(format!("unknown scope `{scope}`"));
        }
        if !scopes.iter().any(|s| s == scope) {
            scopes.push(scope.to_owned());
        }
    }
    if scopes.is_empty() {
        return Err("no scopes".into());
    }
    Ok(scopes)
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// How far this test thread's wall clock is ahead of the system's.
        pub(super) static WALL_OFFSET_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    pub(super) fn jump_wall(by_ms: u64) {
        WALL_OFFSET_MS.with(|offset| offset.set(offset.get() + by_ms));
    }

    /// `rejectMcpClientAudience`: an MCP OAuth token works on `/mcp` only, never as a native
    /// bearer, for a WebSocket ticket, or behind a ticket minted before.
    #[test]
    fn mcp_client_sessions_are_refused_outside_mcp() {
        let store = AuthStore::in_memory();
        let issued = store
            .issue_mcp_client_session(
                "Conn · agent",
                "full-access",
                false,
                ClientInfo::default(),
                MCP_CLIENT_SESSION_TTL_MS,
            )
            .unwrap();
        assert!(
            store
                .authenticate_mcp_client(&issued.token)
                .unwrap()
                .is_some(),
            "/mcp takes it"
        );
        assert!(
            store.authenticate_bearer(&issued.token).unwrap().is_none(),
            "a native bearer path refuses it"
        );
        assert!(
            store
                .issue_ticket(&issued.token, Some("rpc"))
                .unwrap()
                .is_none(),
            "no WebSocket ticket for it"
        );
        // A ticket that names the session (as one minted before this check) is refused too.
        let ticket = "fixture-ticket";
        crate::lock(&store.tickets).insert_raw(
            hash(ticket),
            Ticket {
                session: hash(&issued.token),
                audience: None,
                expires_at_ms: now_ms() + 60_000,
            },
        );
        assert!(store.authenticate_ticket(ticket, "rpc").unwrap().is_none());
    }

    /// Orbit freezes a container and its wall clock jumps on wake. Every expiry here reads
    /// the wall clock, as T3's `PairingGrantStore.ts` and `SessionStore.ts` read
    /// `DateTime.now`: a 5-minute pairing code and WebSocket ticket are gone after 10
    /// minutes, a 30-day session lives through 3 days and ends after 30.
    #[test]
    fn expiries_follow_the_wall_clock_after_a_freeze() {
        const MIN: u64 = MINUTE_MS;
        let store = AuthStore::in_memory();
        let session = store
            .issue_session(SessionRequest {
                scopes: vec!["access:read".into()],
                label: None,
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let id = session.principal.session_id.clone();
        let fresh_code = |ttl| store.issue_pairing_code(None, ttl).unwrap().code;
        let pairing = |code: &str| store.exchange(code, None, ClientInfo::bot(None)).is_ok();
        let ticket = || {
            store
                .issue_ticket(&session.token, Some("rpc"))
                .unwrap()
                .unwrap()
                .0
        };

        let code = fresh_code(PAIRING_CODE_TTL_MS);
        let startup_code = fresh_code(24 * 60 * MINUTE_MS);
        let rpc_ticket = ticket();
        assert!(
            pairing(&fresh_code(PAIRING_CODE_TTL_MS)),
            "a fresh code pairs"
        );
        assert!(
            store
                .authenticate_ticket(&ticket(), "rpc")
                .unwrap()
                .is_some()
        );
        jump_wall(10 * MIN);
        assert!(!pairing(&code), "a 5-minute code after 10 minutes");
        assert!(
            store
                .authenticate_ticket(&rpc_ticket, "rpc")
                .unwrap()
                .is_none()
        );
        assert!(store.authenticate_bearer(&session.token).unwrap().is_some());
        assert!(store.session_active(&id).unwrap());

        let code = fresh_code(PAIRING_CODE_TTL_MS);
        jump_wall(2 * 60 * MIN);
        assert!(!pairing(&code), "a 5-minute code after 2 hours");
        assert!(
            store.session_active(&id).unwrap(),
            "a 30-day session after 2 hours"
        );

        let rpc_ticket = ticket();
        jump_wall(3 * 24 * 60 * MIN);
        assert!(!pairing(&startup_code), "a 24-hour code after 3 days");
        assert!(
            store
                .authenticate_ticket(&rpc_ticket, "rpc")
                .unwrap()
                .is_none()
        );
        assert!(store.authenticate_bearer(&session.token).unwrap().is_some());
        assert!(
            store.session_active(&id).unwrap(),
            "a 30-day session after 3 days"
        );

        jump_wall(27 * 24 * 60 * MIN);
        assert!(store.authenticate_bearer(&session.token).unwrap().is_none());
        assert!(
            !store.session_active(&id).unwrap(),
            "the session ends at 30 days"
        );
    }

    /// A stored, historical code for a session the Orbit Gateway holds ([`SUBJECT_ORBIT_HELD`]),
    /// with the standard scopes: the pairing that still grants a session that may enter
    /// (plan 227).
    fn held_code(store: &AuthStore, ttl_ms: u64) -> IssuedPairingCode {
        store
            .seed_orbit_held_pairing_for_test(PairingRequest::standard(None, ttl_ms))
            .unwrap()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("conn-server-{name}-{}", random_hex(6)));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_ttls_and_scopes_like_the_cli() {
        assert_eq!(parse_ttl_ms("5m"), Some(5 * MINUTE_MS));
        assert_eq!(parse_ttl_ms("15 minutes"), Some(15 * MINUTE_MS));
        assert_eq!(parse_ttl_ms("1h"), Some(60 * MINUTE_MS));
        assert_eq!(parse_ttl_ms("30d"), Some(30 * 24 * 60 * MINUTE_MS));
        assert_eq!(parse_ttl_ms("90s"), Some(90_000));
        assert_eq!(parse_ttl_ms("soon"), None);
        assert_eq!(parse_ttl_ms("0m"), None);
        assert_eq!(parse_ttl_ms("until-revoked"), Some(MAX_TTL_MS));
        assert_eq!(parse_session_ttl("until-revoked"), Some(MAX_TTL_MS));
        assert_eq!(parse_session_ttl("30d"), None);
        assert_eq!(
            parse_scopes("access:read,access:write access:read").unwrap(),
            vec!["access:read", "access:write"]
        );
        assert!(parse_scopes("review:write").is_err());
        assert!(parse_scopes("").is_err());
    }

    /// A stored peer-link code is purpose-bound: it is never announced as a pairing link nor
    /// listed, here or in another process that reads the file (`PairingGrantStore.issue`,
    /// `EnvironmentAuth.listPairingLinks`). It can be spent nowhere: every spend is refused
    /// and the code stays stored and unspent, announcing nothing.
    #[test]
    fn peer_link_codes_stay_out_of_pairing_links_and_events() {
        let dir = temp_dir("auth-peer-link-hidden");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let other = AuthStore::open(file).unwrap();
        let mut events = store.subscribe();
        let mut other_events = other.subscribe();
        let issued = store
            .seed_pairing_for_test(PEER_LINK_PAIRING_SUBJECT_PREFIX, "auto", None, None)
            .unwrap();
        assert!(events.try_recv().is_err(), "an upsert was announced");
        assert!(store.pairing_links().is_empty());
        assert!(store.pairing_link(&issued.id).is_none());
        assert!(other.pairing_links().is_empty());
        assert!(other.pairing_link(&issued.id).is_none());
        assert!(
            other_events.try_recv().is_err(),
            "a reload announced the code"
        );
        // A plain code is still listed and announced.
        let plain = store.issue_pairing_code(None, PAIRING_CODE_TTL_MS).unwrap();
        assert!(matches!(
            events.try_recv(),
            Ok(AccessChange::PairingLinkUpserted(id)) if id == plain.id
        ));
        assert_eq!(store.pairing_links().len(), 1);
        // Spending the peer-link code is refused as an unknown code, at its own access and
        // at another: nothing is announced, here or on a reload, and the code is not spent.
        let _ = other_events.try_recv();
        for access in ["auto", "read-only"] {
            assert_eq!(
                store
                    .consume_mcp_code(&issued.code, access)
                    .map(|g| g.access),
                Err(McpCodeError::UnknownOrUsed),
                "a stored peer-link code signed in at {access}"
            );
        }
        assert!(
            store
                .exchange(&issued.code, None, ClientInfo::default())
                .is_err(),
            "a stored peer-link code is not a device pairing code"
        );
        assert!(events.try_recv().is_err(), "a refusal was announced");
        // Still stored for a process that opens the file afresh (nothing was rewritten).
        let reopened = AuthStore::open(dir.join("auth.json")).unwrap();
        assert!(
            reopened.consume_mcp_code(&issued.code, "auto").is_err(),
            "a stored peer-link code signed in after a reload"
        );
        assert_eq!(other.pairing_links().len(), 1);
        while let Ok(change) = other_events.try_recv() {
            assert!(
                !matches!(&change, AccessChange::PairingLinkRemoved(id) if *id == issued.id),
                "a reload announced the refused code"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pairing_codes_are_single_use_and_case_insensitive() {
        let store = AuthStore::in_memory();
        let issued = held_code(&store, PAIRING_CODE_TTL_MS);
        assert_eq!(issued.code.len(), PAIRING_CODE_LENGTH);
        assert!(
            issued
                .code
                .bytes()
                .all(|b| PAIRING_CODE_ALPHABET.contains(&b))
        );
        assert_eq!(store.pairing_links().len(), 1);
        let session = store
            .exchange(
                &issued.code.to_ascii_lowercase(),
                None,
                ClientInfo::default(),
            )
            .unwrap();
        assert_eq!(session.principal.scopes.len(), STANDARD_SCOPES.len());
        assert!(store.pairing_links().is_empty());
        assert_eq!(
            store
                .exchange(&issued.code, None, ClientInfo::default())
                .unwrap_err(),
            ExchangeError::InvalidCredential
        );
        assert_eq!(
            store.authenticate_bearer(&session.token).unwrap(),
            Some(session.principal)
        );
        assert_eq!(store.authenticate_bearer("nope").unwrap(), None);
    }

    #[test]
    fn exchange_narrows_and_checks_scopes() {
        let store = AuthStore::in_memory();
        let code = store
            .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
            .unwrap()
            .code;
        assert_eq!(
            store
                .exchange(&code, Some(&["root".into()]), ClientInfo::default())
                .unwrap_err(),
            ExchangeError::InvalidScope
        );
        // A rejected scope does not spend the code.
        let session = store
            .exchange(
                &code,
                Some(&["orchestration:read".into()]),
                ClientInfo::default(),
            )
            .unwrap();
        assert_eq!(
            session.principal.scopes,
            vec!["orchestration:read".to_owned()]
        );
        let code = store
            .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
            .unwrap()
            .code;
        assert_eq!(
            store
                .exchange(&code, Some(&["review:write".into()]), ClientInfo::default())
                .unwrap_err(),
            ExchangeError::ScopeNotGranted
        );
    }

    #[test]
    fn a_scoped_link_grants_only_its_scopes_and_keeps_its_label() {
        let store = AuthStore::in_memory();
        let scopes: Vec<String> = ["relay:read", "access:read", "access:write", "relay:write"]
            .map(str::to_owned)
            .into();
        let issued = store
            .issue_pairing(PairingRequest {
                scopes: scopes.clone(),
                label: Some("node via Orbit".into()),
                ttl_ms: PAIRING_CODE_TTL_MS,
                session_ttl_ms: None,
            })
            .unwrap();
        let link = &store.pairing_links()[0];
        assert_eq!(link.label.as_deref(), Some("node via Orbit"));
        assert_eq!(link.permissions.as_ref().unwrap().len(), 4);
        let session = store
            .exchange(&issued.code, None, ClientInfo::default())
            .unwrap();
        assert_eq!(session.principal.scopes, scopes);
        assert_eq!(session.client.label.as_deref(), Some("node via Orbit"));
    }

    #[test]
    fn expired_codes_are_refused() {
        let store = AuthStore::in_memory();
        let code = store.issue_pairing_code(None, 0).unwrap().code;
        assert_eq!(
            store
                .exchange(&code, None, ClientInfo::default())
                .unwrap_err(),
            ExchangeError::InvalidCredential
        );
    }

    #[test]
    fn tickets_are_bound_to_their_route_and_session() {
        let store = AuthStore::in_memory();
        let code = held_code(&store, PAIRING_CODE_TTL_MS).code;
        let session = store.exchange(&code, None, ClientInfo::default()).unwrap();
        assert!(
            store
                .issue_ticket("not-a-token", Some("rpc"))
                .unwrap()
                .is_none()
        );
        let (rpc, _) = store
            .issue_ticket(&session.token, Some("rpc"))
            .unwrap()
            .unwrap();
        assert_eq!(
            store.authenticate_ticket(&rpc, "rpc").unwrap(),
            Some(session.principal.clone())
        );
        assert_eq!(store.authenticate_ticket(&rpc, "media").unwrap(), None);
        let (any, _) = store.issue_ticket(&session.token, None).unwrap().unwrap();
        assert!(store.authenticate_ticket(&any, "media").unwrap().is_some());
        // The bearer token itself is not a ticket.
        assert_eq!(
            store.authenticate_ticket(&session.token, "rpc").unwrap(),
            None
        );
    }

    /// `sessionTtl: "until-revoked"` on a code: the session it grants lasts until revoked,
    /// through a restart. Codes without it keep the 30-day default.
    #[test]
    fn a_code_with_a_session_ttl_grants_a_long_session() {
        let dir = temp_dir("auth-session-ttl");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let long = store
            .issue_pairing(PairingRequest {
                session_ttl_ms: Some(MAX_TTL_MS),
                ..PairingRequest::standard(None, PAIRING_CODE_TTL_MS)
            })
            .unwrap();
        assert!(long.expires_at_ms <= now_ms() + PAIRING_CODE_TTL_MS);
        let long_approval = store
            .seed_pairing_for_test(MCP_APPROVAL_SUBJECT_PREFIX, "auto", None, Some(MAX_TTL_MS))
            .unwrap();
        let plain = store
            .seed_pairing_for_test(MCP_APPROVAL_SUBJECT_PREFIX, "auto", None, None)
            .unwrap();
        let store = AuthStore::open(file).unwrap();
        let before = now_ms();
        let issued = store
            .exchange(&long.code, None, ClientInfo::default())
            .unwrap();
        assert!(issued.principal.expires_at_ms >= before + MAX_TTL_MS);
        assert_eq!(
            store.consume_mcp_code(&long_approval.code, "auto").unwrap(),
            McpGrant {
                access: "auto".into(),
                session_ttl_ms: MAX_TTL_MS
            }
        );
        assert_eq!(
            store
                .consume_mcp_code(&plain.code, "auto")
                .unwrap()
                .session_ttl_ms,
            MCP_CLIENT_SESSION_TTL_MS
        );
        let default = store
            .exchange(
                &store
                    .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
                    .unwrap()
                    .code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        assert!(default.principal.expires_at_ms <= now_ms() + SESSION_TTL_MS);
        fs::remove_dir_all(dir).unwrap();
    }

    /// `extend` moves a session's end out but never in, announces it, and a revoke still ends
    /// an until-revoked session at once.
    #[test]
    fn extend_never_shortens_and_revoke_still_ends_the_session() {
        let store = AuthStore::in_memory();
        let me = store
            .issue_session(SessionRequest {
                scopes: vec!["access:write".into()],
                label: None,
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let held = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: None,
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let id = held.principal.session_id.clone();
        let mut changes = store.subscribe();
        let long = store.extend_session(&id, MAX_TTL_MS).unwrap().unwrap();
        assert!(long >= held.principal.expires_at_ms + MAX_TTL_MS - SESSION_TTL_MS);
        assert_eq!(
            changes.try_recv().unwrap(),
            AccessChange::ClientUpserted(id.clone())
        );
        assert_eq!(
            store
                .authenticate_bearer(&held.token)
                .unwrap()
                .unwrap()
                .expires_at_ms,
            long
        );
        assert_eq!(store.extend_session(&id, MINUTE_MS).unwrap(), Ok(long));
        assert_eq!(
            store.extend_session("no-such-session", MAX_TTL_MS).unwrap(),
            Err(ExtendError::NotFound)
        );
        assert_eq!(
            store
                .revoke_session(Some(&me.principal.session_id), &id)
                .unwrap(),
            Ok(true)
        );
        assert_eq!(store.authenticate_bearer(&held.token).unwrap(), None);
    }

    #[test]
    fn revocation_ends_the_session_and_its_tickets_and_announces_it() {
        let store = AuthStore::in_memory();
        let mut changes = store.subscribe();
        let me = store
            .exchange(
                &held_code(&store, PAIRING_CODE_TTL_MS).code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let other = store
            .exchange(
                &held_code(&store, PAIRING_CODE_TTL_MS).code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let (ticket, _) = store
            .issue_ticket(&other.token, Some("rpc"))
            .unwrap()
            .unwrap();
        let me_id = me.principal.session_id.as_str();
        assert_eq!(
            store.revoke_session(Some(me_id), me_id).unwrap(),
            Err(RevokeCurrentSession)
        );
        let sessions = store.client_sessions(Some(me_id));
        assert_eq!(sessions.len(), 2);
        assert!(sessions.iter().any(|s| s.current));
        let other_id = other.principal.session_id.clone();
        assert_eq!(
            store.revoke_session(Some(me_id), &other_id).unwrap(),
            Ok(true)
        );
        assert_eq!(
            store.revoke_session(Some(me_id), &other_id).unwrap(),
            Ok(false)
        );
        assert_eq!(store.authenticate_bearer(&other.token).unwrap(), None);
        assert_eq!(store.authenticate_ticket(&ticket, "rpc").unwrap(), None);
        assert!(!store.session_active(&other_id).unwrap());
        let mut seen = Vec::new();
        while let Ok(change) = changes.try_recv() {
            seen.push(change);
        }
        assert!(seen.contains(&AccessChange::ClientRemoved(other_id)));
        assert_eq!(store.revoke_other_sessions(me_id).unwrap(), 0);
    }

    #[test]
    fn connections_mark_a_session_connected_until_the_socket_closes() {
        let store = AuthStore::in_memory();
        let session = store
            .exchange(
                &store
                    .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
                    .unwrap()
                    .code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let id = session.principal.session_id;
        let guard = store.connect(&id);
        let listed = store.client_session(&id, None).unwrap();
        assert!(listed.connected);
        assert!(listed.last_connected_at.is_some());
        drop(guard);
        assert!(!store.client_session(&id, None).unwrap().connected);
    }

    /// Opening a socket touches no file: the connect time lives in memory.
    #[test]
    fn connecting_does_not_write_the_file() {
        let dir = temp_dir("auth-connect");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let session = store
            .exchange(
                &store
                    .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
                    .unwrap()
                    .code,
                None,
                ClientInfo::default(),
            )
            .unwrap();
        let db_path = dir.join(crate::laravel_app::APP_DB_FILE);
        let db = store.db.as_ref().unwrap();
        let rev_before = db.read_revision().unwrap();
        let mtime_before = fs::metadata(&db_path).unwrap().modified().unwrap();
        let id = session.principal.session_id;
        let mut changes = store.subscribe();
        let guard = store.connect(&id);
        assert_eq!(db.read_revision().unwrap(), rev_before);
        assert_eq!(
            fs::metadata(&db_path).unwrap().modified().unwrap(),
            mtime_before
        );
        assert_eq!(
            changes.try_recv().unwrap(),
            AccessChange::ClientUpserted(id.clone())
        );
        let listed = store.client_session(&id, None).unwrap();
        assert!(listed.connected);
        assert!(listed.last_connected_at.is_some());
        // Another process's write does not lose it.
        let cli = AuthStore::open(file).unwrap();
        cli.issue_pairing_code(None, PAIRING_CODE_TTL_MS).unwrap();
        assert!(
            store
                .client_session(&id, None)
                .unwrap()
                .last_connected_at
                .is_some()
        );
        drop(guard);
        assert!(!store.client_session(&id, None).unwrap().connected);
        fs::remove_dir_all(dir).unwrap();
    }

    fn restore_previous_auth_schema(dir: &Path) {
        rusqlite::Connection::open(dir.join(crate::laravel_app::APP_DB_FILE))
            .expect("open auth database")
            .execute_batch(
                "DELETE FROM migrations WHERE migration = '2026_12_21_000012_drop_t3_auth';
                 ALTER TABLE auth_sessions ADD COLUMN t3_signed BOOLEAN DEFAULT 0;
                 ALTER TABLE pairing_links ADD COLUMN t3 BOOLEAN DEFAULT 0;
                 CREATE TABLE auth_spent_t3_pairings (id TEXT PRIMARY KEY, expires_at_ms INTEGER);",
            )
            .expect("restore previous auth schema");
    }

    #[test]
    fn digest_only_import_keeps_revoked_sessions_and_spent_links_absent() {
        let dir = temp_dir("auth-digest-only");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let code = held_code(&store, PAIRING_CODE_TTL_MS).code;
        let session = store.exchange(&code, None, ClientInfo::default()).unwrap();
        let link = store.issue_pairing_code(None, PAIRING_CODE_TTL_MS).unwrap();
        let stale = serde_json::to_vec(&snapshot_from_state(&store.lock()).file).unwrap();

        assert!(
            store
                .revoke_session(None, &session.principal.session_id)
                .unwrap()
                .unwrap()
        );
        store
            .exchange(&link.code, None, ClientInfo::default())
            .unwrap();
        store
            .exec_sql_for_test(
                "DELETE FROM legacy_imports
             WHERE source IN ('auth_json', 'auth_json_v2', 'auth_json_native');
             INSERT INTO auth_meta (key, int_value) VALUES ('auth_json_carry_digest:abc123', 1);",
            )
            .unwrap();
        drop(store);
        restore_previous_auth_schema(&dir);

        for _ in 0..2 {
            // Simulate a leftover file even if the previous open retired it.
            conn_support::fs::write_private(&file, &stale).unwrap();
            let reopened = AuthStore::open(file.clone()).unwrap();
            assert!(
                reopened
                    .authenticate_bearer(&session.token)
                    .unwrap()
                    .is_none()
            );
            assert!(reopened.pairing_links().is_empty());
            assert!(matches!(
                reopened.exchange(&link.code, None, ClientInfo::default()),
                Err(ExchangeError::InvalidCredential)
            ));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_auth_survives_the_drop_migration_and_only_hashes_are_stored() {
        let dir = temp_dir("auth");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let code = held_code(&store, PAIRING_CODE_TTL_MS).code;
        let session = store.exchange(&code, None, ClientInfo::default()).unwrap();
        let link = store
            .issue_pairing_code(Some("later".into()), PAIRING_CODE_TTL_MS)
            .unwrap();
        let db_bytes = fs::read(dir.join(crate::laravel_app::APP_DB_FILE)).unwrap();
        assert!(
            !db_bytes
                .windows(session.token.len())
                .any(|w| w == session.token.as_bytes())
        );
        assert!(
            !db_bytes
                .windows(link.code.len())
                .any(|w| w == link.code.as_bytes())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.join(crate::laravel_app::APP_KEY_FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(store);
        restore_previous_auth_schema(&dir);
        let reopened = AuthStore::open(file).unwrap();
        assert_eq!(
            reopened.authenticate_bearer(&session.token).unwrap(),
            Some(session.principal)
        );
        assert_eq!(reopened.pairing_links().len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A write that fails leaves memory as it was: the code stays unspent, no session appears
    /// that nobody holds, and the caller learns it was a storage failure.
    #[test]
    fn a_failed_write_changes_nothing() {
        let dir = temp_dir("auth-readonly");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file.clone()).unwrap();
        let code = held_code(&store, PAIRING_CODE_TTL_MS).code;
        let db = store.db.as_ref().unwrap();
        let rev_before = db.read_revision().unwrap();
        // Force a SQLite write failure inside the transaction.
        store
            .exec_sql_for_test(
                "CREATE TRIGGER fail_auth_insert BEFORE INSERT ON auth_sessions
                 BEGIN SELECT RAISE(ABORT, 'simulated storage failure'); END",
            )
            .unwrap();
        let failed = store.exchange(&code, None, ClientInfo::default());
        let sessions_while_failed = store.client_sessions(None).len();
        let links_while_failed = store.pairing_links().len();
        store
            .exec_sql_for_test("DROP TRIGGER fail_auth_insert")
            .unwrap();
        assert_eq!(failed.unwrap_err(), ExchangeError::Storage);
        assert_eq!((sessions_while_failed, links_while_failed), (0, 1));
        assert_eq!(db.read_revision().unwrap(), rev_before);
        // The next write saves only what it made; the code still works once.
        let session = store.exchange(&code, None, ClientInfo::default()).unwrap();
        let reopened = AuthStore::open(file).unwrap();
        assert_eq!(reopened.client_sessions(None).len(), 1);
        assert!(
            reopened
                .authenticate_bearer(&session.token)
                .unwrap()
                .is_some()
        );
        assert!(reopened.pairing_links().is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn another_process_writes_are_seen_and_announced() {
        let dir = temp_dir("auth-shared");
        let file = dir.join("auth.json");
        let server = AuthStore::open(file.clone()).unwrap();
        let mut changes = server.subscribe();
        // What `auth session issue` does in its own process while the server runs.
        let cli = AuthStore::open(file).unwrap();
        let issued = cli
            .issue_session(SessionRequest {
                scopes: vec!["access:read".into(), "access:write".into()],
                label: Some("Orbit Gateway".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let principal = server.authenticate_bearer(&issued.token).unwrap().unwrap();
        assert_eq!(principal.subject, SUBJECT_CLI_SESSION);
        assert_eq!(
            changes.try_recv().unwrap(),
            AccessChange::ClientUpserted(principal.session_id.clone())
        );
        let listed = server.client_session(&principal.session_id, None).unwrap();
        assert_eq!(listed.client.label.as_deref(), Some("Orbit Gateway"));
        // The server's own write keeps the CLI's session.
        server
            .issue_pairing_code(None, PAIRING_CODE_TTL_MS)
            .unwrap();
        assert!(cli.authenticate_bearer(&issued.token).unwrap().is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_desktop_credential_is_reusable_and_rotates_with_its_secret() {
        let store = AuthStore::in_memory();
        assert!(
            store
                .exchange("desktop-token", None, ClientInfo::default())
                .is_err()
        );
        store.set_desktop_bootstrap(DesktopBootstrap::new("desktop-token".into(), None, false));
        assert_eq!(store.descriptor()["policy"], "desktop-managed-local");
        for _ in 0..2 {
            let session = store
                .exchange("desktop-token", None, ClientInfo::default())
                .unwrap();
            assert_eq!(session.principal.subject, SUBJECT_DESKTOP_BOOTSTRAP);
        }
        store.set_desktop_bootstrap(DesktopBootstrap::new(
            "ignored".into(),
            Some("s3cret".into()),
            true,
        ));
        assert_eq!(
            store.descriptor()["bootstrapMethods"],
            serde_json::json!(["desktop-bootstrap", "one-time-token"])
        );
        let window = now_ms() / DESKTOP_TOKEN_WINDOW_MS;
        assert!(
            store
                .exchange(
                    &desktop_token("s3cret", window),
                    None,
                    ClientInfo::default()
                )
                .is_ok()
        );
        assert!(
            store
                .exchange(
                    &desktop_token("s3cret", window - 1),
                    None,
                    ClientInfo::default()
                )
                .is_ok()
        );
        assert!(
            store
                .exchange(
                    &desktop_token("s3cret", window - 2),
                    None,
                    ClientInfo::default()
                )
                .is_err()
        );
        assert!(
            store
                .exchange("ignored", None, ClientInfo::default())
                .is_err()
        );
    }

    /// `replaceActiveForSubjectAndMethod`: each desktop exchange replaces the desktop's
    /// earlier session, so they do not pile up. Other sessions stay.
    #[test]
    fn a_desktop_exchange_replaces_the_earlier_desktop_session() {
        let store = AuthStore::in_memory();
        store.set_desktop_bootstrap(DesktopBootstrap::new("desktop-token".into(), None, false));
        let other = store
            .issue_session(SessionRequest {
                scopes: vec!["access:read".into()],
                label: None,
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let first = store
            .exchange("desktop-token", None, ClientInfo::default())
            .unwrap();
        let mut changes = store.subscribe();
        let second = store
            .exchange("desktop-token", None, ClientInfo::default())
            .unwrap();
        assert_eq!(store.authenticate_bearer(&first.token).unwrap(), None);
        assert!(store.authenticate_bearer(&second.token).unwrap().is_some());
        assert!(store.authenticate_bearer(&other.token).unwrap().is_some());
        assert_eq!(store.client_sessions(None).len(), 2);
        let mut seen = Vec::new();
        while let Ok(change) = changes.try_recv() {
            seen.push(change);
        }
        assert!(seen.contains(&AccessChange::ClientRemoved(first.principal.session_id)));
    }

    /// A scope this build does not know (a newer CLI wrote it) is left out of `permissions`,
    /// never sent as `null`.
    #[test]
    fn unknown_scopes_are_left_out_of_permissions() {
        let store = AuthStore::in_memory();
        let issued = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into(), "future:scope".into()],
                label: None,
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .unwrap();
        let listed = store
            .client_session(&issued.principal.session_id, None)
            .unwrap();
        let json = serde_json::to_value(&listed).unwrap();
        assert_eq!(
            json["permissions"],
            serde_json::json!(["orchestration:read"])
        );
    }

    /// No TTL can overflow an expiry; the CLI takes any number.
    #[test]
    fn huge_ttls_saturate_to_the_cap() {
        let store = AuthStore::in_memory();
        let issued = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: None,
                subject: None,
                ttl_ms: u64::MAX,
            })
            .unwrap();
        assert!(store.authenticate_bearer(&issued.token).unwrap().is_some());
        assert!(issued.principal.expires_at_ms <= now_ms() + MAX_TTL_MS);
        let code = store.issue_pairing_code(None, u64::MAX).unwrap();
        assert!(code.expires_at_ms > now_ms());
    }

    #[test]
    fn user_agents_describe_the_client() {
        let info = ClientInfo::from_request(
            Some("Phone".into()),
            None,
            None,
            Some(
                "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Mobile/15E148 Safari/604.1",
            ),
            Some("10.0.0.2".into()),
        );
        assert_eq!(info.device_type, "mobile");
        assert_eq!(info.os.as_deref(), Some("iOS"));
        assert_eq!(info.browser.as_deref(), Some("Safari"));
        let contract = info.to_contract();
        assert_eq!(contract.ip_address.as_deref(), Some("10.0.0.2"));
    }

    #[test]
    fn auth_import_rejects_unknown_credential_fields_without_logging_values() {
        let dir = temp_dir("auth-unknown-field");
        let file = dir.join("auth.json");
        let (_, session) = new_session(
            SUBJECT_CLI_SESSION.into(),
            vec![],
            ClientInfo::default(),
            MINUTE_MS,
        );
        let mut row = serde_json::to_value(session).unwrap();
        row["synthetic-private-field"] = serde_json::json!("synthetic-private-value");
        let legacy = serde_json::json!({"version": 1, "sessions": [row], "pairingLinks": []});
        fs::write(&file, legacy.to_string()).unwrap();
        let err = AuthStore::open(file).expect_err("unknown credential format");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(!err.to_string().contains("synthetic-private"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn legacy_import_failure_does_not_mark_imported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("auth-legacy-retry");
        let auth_path = dir.join("auth.json");
        let later = now_ms() + 60 * MINUTE_MS;
        let token = "legacy-retry-token";
        let legacy = AuthFile {
            version: 1,
            sessions: vec![StoredSession {
                id: "s-retry".into(),
                token_hash: hex(&hash(token)),
                subject: SUBJECT_CLI_SESSION.into(),
                scopes: vec!["orchestration:read".into()],
                method: METHOD_BEARER.into(),
                client: ClientInfo::default(),
                issued_at_ms: now_ms(),
                expires_at_ms: later,
                last_connected_at_ms: None,
                runtime_mode_ceiling: None,
                peer_link: false,
            }],
            pairing_links: Vec::new(),
        };
        conn_support::fs::write_private(&auth_path, &serde_json::to_vec(&legacy).unwrap()).unwrap();

        // Make auth.json unreadable: open must fail and leave legacy_imports unmarked.
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o000)).unwrap();
        let err = AuthStore::open(auth_path.clone()).expect_err("unreadable auth.json must fail");
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        // Restore permissions and retry: legacy_imports("auth_json") must not have been written,
        // so the retry imports the session from auth.json.
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o600)).unwrap();
        let store = AuthStore::open(auth_path).expect("retry after restoring permissions succeeds");
        let principal = store
            .authenticate_bearer(token)
            .unwrap()
            .expect("legacy session imported on retry");
        assert_eq!(principal.session_id, "s-retry");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Finding 1: Two independent `AuthStore` instances racing a session revocation against a
    /// concurrent pairing/session write must serialize inside SQLite's write lock so the revoked
    /// session can never be resurrected by a stale snapshot.
    #[test]
    fn concurrent_cross_process_writes_do_not_resurrect_revoked_sessions() {
        let dir = temp_dir("auth-concurrent-writes");
        let file = dir.join("auth.json");
        let server = AuthStore::open(file.clone()).expect("open server auth store");
        let cli = AuthStore::open(file.clone()).expect("open cli auth store");

        let mut victims = Vec::new();
        for i in 0..20 {
            let issued = server
                .issue_session(SessionRequest {
                    scopes: vec!["orchestration:read".into()],
                    label: Some(format!("victim-{i}")),
                    subject: None,
                    ttl_ms: SESSION_TTL_MS,
                })
                .expect("issue victim session");
            victims.push(issued);
        }

        // Prime CLI's in-memory cache so it holds all 20 victim sessions before racing.
        for victim in &victims {
            assert!(
                cli.authenticate_bearer(&victim.token)
                    .expect("prime cli auth")
                    .is_some(),
                "cli should initially see victim session"
            );
        }

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let server_revoker = Arc::clone(&server);
        let cli_writer = Arc::clone(&cli);
        let victim_ids: Vec<String> = victims
            .iter()
            .map(|v| v.principal.session_id.clone())
            .collect();
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);

        let revoker_handle = std::thread::spawn(move || {
            b1.wait();
            for id in &victim_ids {
                let revoked = server_revoker
                    .revoke_session(None, id)
                    .expect("revoke session io")
                    .expect("revoke other session");
                assert!(revoked, "victim session {id} must be revoked");
            }
        });

        let writer_handle = std::thread::spawn(move || {
            b2.wait();
            let mut created_tokens = Vec::new();
            for i in 0..20 {
                cli_writer
                    .issue_pairing_code(Some(format!("cli-link-{i}")), PAIRING_CODE_TTL_MS)
                    .expect("cli issue pairing code");
                let created = cli_writer
                    .issue_session(SessionRequest {
                        scopes: vec!["orchestration:read".into()],
                        label: Some(format!("cli-session-{i}")),
                        subject: None,
                        ttl_ms: SESSION_TTL_MS,
                    })
                    .expect("cli issue session");
                created_tokens.push(created.token);
            }
            created_tokens
        });

        revoker_handle.join().expect("revoker thread");
        let created_tokens = writer_handle.join().expect("writer thread");

        let reopened = AuthStore::open(file).expect("reopen auth store");
        for victim in &victims {
            assert!(
                server
                    .authenticate_bearer(&victim.token)
                    .expect("server check")
                    .is_none(),
                "revoked session must stay revoked on server"
            );
            assert!(
                cli.authenticate_bearer(&victim.token)
                    .expect("cli check")
                    .is_none(),
                "revoked session must stay revoked on cli"
            );
            assert!(
                reopened
                    .authenticate_bearer(&victim.token)
                    .expect("reopened check")
                    .is_none(),
                "revoked session must stay revoked after reopen"
            );
        }
        for token in &created_tokens {
            assert!(
                reopened
                    .authenticate_bearer(token)
                    .expect("reopened check created")
                    .is_some(),
                "concurrently created cli session must survive"
            );
        }
        assert_eq!(
            reopened.pairing_links().len(),
            20,
            "all concurrently issued pairing links must survive"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Finding 2: `load_db_state()` reads all auth tables and `auth_meta.revision` inside ONE
    /// SQLite read transaction so a concurrent revocation/update can never pair stale session rows
    /// with a newer revision.
    #[test]
    fn load_db_state_reads_consistent_snapshot_and_revision() {
        let dir = temp_dir("auth-consistent-snapshot");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file).expect("open auth store");
        let db = store.db.as_ref().expect("auth db");
        let db_path = dir.join(crate::laravel_app::APP_DB_FILE);

        // Seed revision = 1 with matching session `rev-1`.
        let later = ms_to_i64(now_ms() + 60 * MINUTE_MS);
        let issued = ms_to_i64(now_ms());
        {
            let mut conn = open_sqlite_conn(&db_path).expect("open seed conn");
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .expect("seed tx");
            let hash_hex = hex(&hash("token-1"));
            tx.execute(
                "INSERT INTO auth_sessions (
                    session_id, token_hash, subject, scopes_json, method,
                    client_device_type, issued_at_ms, expires_at_ms, peer_link
                ) VALUES (
                    'rev-1', ?1, 'cli-issued-session', '[]', 'bearer-access-token',
                    'bot', ?2, ?3, 0
                )",
                params![hash_hex, issued, later],
            )
            .expect("insert rev-1");
            tx.execute(
                "INSERT INTO auth_meta (key, int_value) VALUES ('revision', 1)
                 ON CONFLICT(key) DO UPDATE SET int_value = 1",
                [],
            )
            .expect("set rev-1");
            tx.commit().expect("commit seed rev-1");
        }

        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_writer = Arc::clone(&done);
        let writer = std::thread::spawn(move || {
            let mut conn = open_sqlite_conn(&db_path).expect("open writer conn");
            for rev in 2i64..=60 {
                let sid = format!("rev-{rev}");
                let tok = hex(&hash(&format!("token-{rev}")));
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .expect("writer tx");
                tx.execute("DELETE FROM auth_sessions", [])
                    .expect("clear sessions");
                tx.execute(
                    "INSERT INTO auth_sessions (
                        session_id, token_hash, subject, scopes_json, method,
                        client_device_type, issued_at_ms, expires_at_ms, peer_link
                    ) VALUES (
                        ?1, ?2, 'cli-issued-session', '[]', 'bearer-access-token',
                        'bot', ?3, ?4, 0
                    )",
                    params![sid, tok, issued, later],
                )
                .expect("insert rev session");
                tx.execute(
                    "UPDATE auth_meta SET int_value = ?1 WHERE key = 'revision'",
                    [rev],
                )
                .expect("update revision");
                tx.commit().expect("atomic revision update");
            }
            done_writer.store(true, std::sync::atomic::Ordering::Release);
        });

        let mut reads = 0usize;
        while !done.load(std::sync::atomic::Ordering::Acquire) || reads < 10 {
            let loaded = db.load_state().expect("atomic load_state");
            assert_eq!(
                loaded.file.sessions.len(),
                1,
                "snapshot must contain exactly 1 session row at rev {}",
                loaded.revision
            );
            assert_eq!(
                loaded.file.sessions[0].id,
                format!("rev-{}", loaded.revision),
                "session row must match auth_meta.revision from the same SQLite snapshot"
            );
            reads += 1;
        }
        writer.join().expect("writer thread");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Finding 5: Authorization paths must fail closed with `AuthError::StoreUnavailable` when
    /// SQLite revision check or reload fails, rather than returning a stale cached session.
    #[test]
    fn auth_refresh_failure_fails_closed_instead_of_returning_stale_cache() {
        let dir = temp_dir("auth-fail-closed");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file).expect("open auth store");

        let native = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some("cached-native".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .expect("issue native session");
        let mcp = store
            .issue_mcp_client_session(
                "cached-mcp",
                "auto",
                false,
                ClientInfo::default(),
                MCP_CLIENT_SESSION_TTL_MS,
            )
            .expect("issue mcp session");
        let (ticket, _) = store
            .issue_ticket(&native.token, Some("rpc"))
            .expect("issue ticket ok")
            .expect("ticket minted");

        // Confirm sessions are cached and authenticate cleanly before DB failure.
        assert!(
            store
                .authenticate_bearer(&native.token)
                .expect("native ok")
                .is_some(),
            "native token should be cached"
        );
        assert!(
            store
                .authenticate_ticket(&ticket, "rpc")
                .expect("ticket ok")
                .is_some(),
            "ticket should authenticate before DB failure"
        );
        assert!(
            store
                .authenticate_mcp_client(&mcp.token)
                .expect("mcp ok")
                .is_some(),
            "mcp token should be cached"
        );

        // Break `auth_meta` so revision checks fail.
        store
            .exec_sql_for_test("DROP TABLE auth_meta")
            .expect("drop auth_meta");

        assert!(
            matches!(
                store.authenticate_bearer(&native.token),
                Err(AuthError::StoreUnavailable(_))
            ),
            "authenticate_bearer must fail closed on DB refresh error"
        );
        assert!(
            matches!(
                store.authenticate_ticket(&ticket, "rpc"),
                Err(AuthError::StoreUnavailable(_))
            ),
            "authenticate_ticket must fail closed on DB refresh error"
        );
        assert!(
            matches!(
                store.authenticate_mcp_client(&mcp.token),
                Err(AuthError::StoreUnavailable(_))
            ),
            "authenticate_mcp_client must fail closed on DB refresh error"
        );
        assert!(
            matches!(
                store.issue_ticket(&native.token, Some("rpc")),
                Err(AuthError::StoreUnavailable(_))
            ),
            "issue_ticket must fail closed on DB refresh error"
        );
        assert!(
            matches!(
                store.session_active(&native.principal.session_id),
                Err(AuthError::StoreUnavailable(_))
            ),
            "session_active must fail closed on DB refresh error"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// Finding 7: Expired WS tickets are actively evicted from `AuthStore`'s bounded ticket ring
    /// so memory cannot grow without bound.
    #[test]
    fn expired_ws_tickets_are_pruned_from_ticket_store() {
        let dir = temp_dir("auth-ws-ticket-prune");
        let file = dir.join("auth.json");
        let store = AuthStore::open(file).expect("open auth store");
        let session = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some("ws-client".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .expect("issue session");

        let mut old_hashes = Vec::new();
        for _ in 0..MAX_TRACKED_TICKETS_PER_SESSION {
            let (ticket, _) = store
                .issue_ticket_with_ttl(&session.token, Some("rpc"), TICKET_TTL_MS)
                .expect("issue ticket ok")
                .expect("ticket minted");
            old_hashes.push(hash(&ticket));
        }
        assert_eq!(
            store.tracked_ticket_count(),
            MAX_TRACKED_TICKETS_PER_SESSION,
            "all live tickets up to the per-session cap should be tracked"
        );

        // Advance test wall clock past `TICKET_TTL_MS`, then issue one fresh ticket to trigger
        // active pruning.
        jump_wall(TICKET_TTL_MS + 1);
        let (fresh_ticket, _) = store
            .issue_ticket_with_ttl(&session.token, Some("rpc"), TICKET_TTL_MS)
            .expect("issue fresh ticket ok")
            .expect("fresh ticket minted");
        assert_eq!(
            store.tracked_ticket_count(),
            1,
            "expired tickets must be pruned from the bounded ring on issue"
        );

        // Verify every expired key was actively removed from storage, not merely filtered on read.
        let remaining_old = old_hashes
            .iter()
            .filter(|h| store.has_ticket_entry(h))
            .count();
        let fresh_present = store.has_ticket_entry(&hash(&fresh_ticket));
        assert_eq!(
            remaining_old, 0,
            "all expired WS ticket keys must be actively evicted from TicketStore"
        );
        assert!(fresh_present, "newly issued WS ticket must remain cached");

        // Also verify real short-TTL expiry + ring cap eviction keeps tracked count bounded.
        for _ in 0..20 {
            let _ = store
                .issue_ticket_with_ttl(&session.token, Some("rpc"), 15)
                .expect("short ttl ticket ok")
                .expect("short ttl ticket minted");
        }
        std::thread::sleep(Duration::from_millis(30));
        let _ = store
            .issue_ticket_with_ttl(&session.token, Some("rpc"), TICKET_TTL_MS)
            .expect("post-sleep ticket ok")
            .expect("post-sleep ticket minted");
        assert_eq!(
            store.tracked_ticket_count(),
            2,
            "all 20 short-TTL tickets must be pruned after real time expiry"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_session_ws_ticket_cap_prevents_cross_session_eviction() {
        let dir = std::env::temp_dir().join(format!(
            "conn-auth-ticket-cap-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let store = AuthStore::open(dir.join("auth.json")).expect("open store");

        let victim = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some("victim".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .expect("victim session");
        let spammer = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some("spammer".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .expect("spammer session");

        let (victim_ticket, _) = store
            .issue_ticket(&victim.token, Some("rpc"))
            .expect("victim ticket ok")
            .expect("victim ticket");

        // Spammer mints far more than MAX_TRACKED_TICKETS_PER_SESSION tickets.
        let mut spammer_tickets = Vec::new();
        for _ in 0..(MAX_TRACKED_TICKETS_PER_SESSION + 20) {
            let (t, _) = store
                .issue_ticket(&spammer.token, Some("rpc"))
                .expect("spammer ticket ok")
                .expect("spammer ticket");
            spammer_tickets.push(t);
        }

        // Victim's unexpired ticket must STILL authenticate!
        assert!(
            store
                .authenticate_ticket(&victim_ticket, "rpc")
                .expect("victim auth ok")
                .is_some(),
            "spammer minting tickets must never evict another session's unexpired ticket"
        );
        // Spammer's oldest ticket was evicted, newest still works.
        assert!(
            store
                .authenticate_ticket(&spammer_tickets[0], "rpc")
                .expect("spammer oldest ok")
                .is_none(),
            "spammer's oldest ticket should be evicted once per-session cap is exceeded"
        );
        assert!(
            store
                .authenticate_ticket(spammer_tickets.last().unwrap(), "rpc")
                .expect("spammer newest ok")
                .is_some(),
            "spammer's newest ticket must remain valid"
        );
        assert_eq!(
            store.tracked_ticket_count(),
            MAX_TRACKED_TICKETS_PER_SESSION + 1
        );

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saturated_ws_ticket_ring_evicts_own_oldest_or_declines_without_evicting_others() {
        let dir = std::env::temp_dir().join(format!(
            "conn-auth-ticket-saturation-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        let store = AuthStore::open(dir.join("auth.json")).expect("open store");

        let sessions_needed = MAX_TRACKED_TICKET_KEYS / MAX_TRACKED_TICKETS_PER_SESSION;
        assert_eq!(
            sessions_needed * MAX_TRACKED_TICKETS_PER_SESSION,
            MAX_TRACKED_TICKET_KEYS
        );

        let mut tokens = Vec::with_capacity(sessions_needed);
        let mut first_tickets = Vec::with_capacity(sessions_needed);
        for i in 0..sessions_needed {
            let issued = store
                .issue_session(SessionRequest {
                    scopes: vec!["orchestration:read".into()],
                    label: Some(format!("client-{i}")),
                    subject: None,
                    ttl_ms: SESSION_TTL_MS,
                })
                .expect("issue session");
            let mut oldest = None;
            for _ in 0..MAX_TRACKED_TICKETS_PER_SESSION {
                let (ticket, _) = store
                    .issue_ticket(&issued.token, Some("rpc"))
                    .expect("issue ticket ok")
                    .expect("ticket");
                if oldest.is_none() {
                    oldest = Some(ticket);
                }
            }
            tokens.push(issued.token);
            first_tickets.push(oldest.expect("at least one ticket"));
        }
        assert_eq!(store.tracked_ticket_count(), MAX_TRACKED_TICKET_KEYS);

        // A new session with 0 tickets in the saturated ring MUST be declined cleanly instead of
        // evicting another client's live unexpired ticket.
        let newcomer = store
            .issue_session(SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some("newcomer".into()),
                subject: None,
                ttl_ms: SESSION_TTL_MS,
            })
            .expect("issue newcomer");
        assert_eq!(
            store.issue_ticket(&newcomer.token, Some("rpc")),
            Err(AuthError::TicketCapacityReached(MAX_TRACKED_TICKET_KEYS)),
            "newcomer must be declined cleanly when all 1,024 slots hold other clients' live tickets"
        );
        assert!(
            store
                .authenticate_ticket(&first_tickets[0], "rpc")
                .expect("auth ok")
                .is_some(),
            "oldest live ticket of session 0 must NOT be evicted by newcomer"
        );

        // An existing session (session 1) that already holds live tickets in the saturated ring
        // succeeds by evicting its OWN oldest ticket while leaving session 0's oldest ticket intact.
        let (fresh_for_s1, _) = store
            .issue_ticket(&tokens[1], Some("rpc"))
            .expect("existing session reissue ok")
            .expect("fresh ticket");
        assert!(
            store
                .authenticate_ticket(&fresh_for_s1, "rpc")
                .expect("fresh auth")
                .is_some(),
            "fresh ticket for session 1 must work"
        );
        assert!(
            store
                .authenticate_ticket(&first_tickets[1], "rpc")
                .expect("s1 oldest auth")
                .is_none(),
            "session 1's own oldest ticket should have been evicted"
        );
        assert!(
            store
                .authenticate_ticket(&first_tickets[0], "rpc")
                .expect("s0 oldest auth")
                .is_some(),
            "session 0's oldest live ticket must STILL remain valid"
        );
        assert_eq!(store.tracked_ticket_count(), MAX_TRACKED_TICKET_KEYS);

        drop(store);
        let _ = fs::remove_dir_all(&dir);
    }
}
