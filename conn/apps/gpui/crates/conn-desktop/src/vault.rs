//! Client for the Vault Mac app, matching Conn's `apps/desktop/src/ipc/methods/vault.ts` and
//! `apps/desktop/src/vault/Logins.ts`.
//!
//! [`VaultClient`] builds Vault's version-1 JSON requests and reads its replies. A
//! [`VaultTransport`] carries each request to Vault and brings back the one reply; the client
//! bounds both frames to 64 KiB, allows at most [`MAX_IN_FLIGHT`] calls at once across the
//! process, and ends every call at its deadline. Passwords and OTP codes are never persisted to
//! disk and live only for the single database open or browser fill call.

use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

#[cfg(any(test, feature = "test-support"))]
pub mod fake;
mod transport;
mod xpc;

pub use transport::{
    ExchangeFuture, MAX_FRAME, MAX_IN_FLIGHT, TransportError, VaultRequestFrame, VaultTransport,
};

/// Database engine reported by a Vault Database entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VaultDatabaseDriver {
    Mysql,
    Pgsql,
    Sqlite,
}

/// Longest any call may take, for a request that may prompt (Touch ID, master password or a
/// passkey panel): a person has to act before Vault replies. Vault gives up on its own at 115
/// seconds. [`VaultClient::with_timeout`] can shorten it, never lengthen it.
pub const INTERACTIVE_TIMEOUT: Duration = Duration::from_secs(125);
/// Longest a request that never prompts (`allowUnlock: false`, a status check) may take: Vault
/// answers from memory in well under a second, or replies `locked`.
pub const PASSIVE_TIMEOUT: Duration = Duration::from_secs(15);

/// TLS requirement reported by a Vault Database entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VaultTls {
    #[serde(rename = "disabled")]
    Disabled,
    #[serde(rename = "required")]
    Required,
    #[serde(rename = "verify-ca")]
    VerifyCa,
    #[serde(rename = "verify-full")]
    VerifyFull,
}

/// High-level status returned by the Vault bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VaultErrorKind {
    Locked,
    Unavailable,
    Error,
}

/// Failure talking to the Vault Mac app bridge.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct VaultError {
    pub kind: VaultErrorKind,
    pub message: String,
}

impl VaultError {
    #[must_use]
    pub fn new(kind: VaultErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    #[must_use]
    pub fn locked() -> Self {
        Self::new(
            VaultErrorKind::Locked,
            "Vault is locked. Unlock Vault to use this connection.",
        )
    }

    #[must_use]
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(VaultErrorKind::Unavailable, message)
    }
}

/// A Database entry listed by Vault (never contains a password).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultDatabase {
    pub id: String,
    pub name: String,
    pub driver: VaultDatabaseDriver,
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub tls: VaultTls,
    pub ssh_host: Option<String>,
    pub ssh_port: Option<u16>,
    pub ssh_user: Option<String>,
    pub organization: Option<String>,
}

/// One Vault Database entry together with its transient password and SSH agent socket.
#[derive(Clone, PartialEq, Eq)]
pub struct VaultDatabaseCredential {
    pub database: VaultDatabase,
    pub password: String,
    pub ssh_agent: Option<String>,
}

impl fmt::Debug for VaultDatabaseCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaultDatabaseCredential")
            .field("database", &self.database)
            .field("password", &"<redacted>")
            .field("ssh_agent", &self.ssh_agent)
            .finish()
    }
}

/// Login field supported by Vault autofill (`CredentialField`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VaultLoginField {
    Username,
    Password,
    Otp,
}

impl VaultLoginField {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Username => "username",
            Self::Password => "password",
            Self::Otp => "otp",
        }
    }
}

/// One login suggestion returned by Vault for an HTTPS origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLoginItem {
    pub id: String,
    pub title: String,
    pub username: Option<String>,
    pub source: String,
    /// The site icon Vault stores for this login, as PNG bytes (already base64-decoded and
    /// checked). `None` when Vault sent none, or sent one that failed the checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_png: Option<Vec<u8>>,
}

/// Longest accepted `icon` text. Vault sends at most 8,000 characters (a 6,000-byte PNG).
const MAX_ICON_BASE64: usize = 12_000;
/// Largest accepted decoded icon.
const MAX_ICON_BYTES: usize = 9_000;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

/// Decodes the optional `icon` of a Vault login suggestion: standard base64 of a PNG, within the
/// size limits. Anything else gives `None`, and the login is still listed.
#[must_use]
pub fn decode_login_icon(icon: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    if icon.is_empty() || icon.len() > MAX_ICON_BASE64 {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(icon)
        .ok()?;
    (bytes.len() > PNG_SIGNATURE.len()
        && bytes.len() <= MAX_ICON_BYTES
        && bytes.starts_with(&PNG_SIGNATURE))
    .then_some(bytes)
}

/// Result of querying Vault login status or suggestions for a page URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VaultLoginsResponse {
    pub status: VaultLoginsStatus,
    pub items: Vec<VaultLoginItem>,
    pub error: Option<String>,
}

/// Status tag for [`VaultLoginsResponse`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VaultLoginsStatus {
    Ok,
    Locked,
    Unavailable,
    Error,
}

/// Result of looking up one login field for browser autofill.
#[derive(Clone, PartialEq, Eq)]
pub enum VaultLoginFillLookup {
    Value(String),
    OriginMismatch,
    ItemNotFound,
    Denied,
    NoValue,
    InsertFailed,
    ProviderUnavailable,
}

impl fmt::Debug for VaultLoginFillLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(_) => f.write_str("Value(<redacted>)"),
            Self::OriginMismatch => f.write_str("OriginMismatch"),
            Self::ItemNotFound => f.write_str("ItemNotFound"),
            Self::Denied => f.write_str("Denied"),
            Self::NoValue => f.write_str("NoValue"),
            Self::InsertFailed => f.write_str("InsertFailed"),
            Self::ProviderUnavailable => f.write_str("ProviderUnavailable"),
        }
    }
}

/// Returns `https://host[:port]` when `value` is a valid HTTPS URL without embedded credentials.
#[must_use]
pub fn https_origin(value: &str) -> Option<String> {
    let parsed = url::Url::parse(value).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" { None } else { Some(origin) }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BridgeRequest<'a> {
    version: u8,
    id: String,
    kind: &'a str,
    mode: &'a str,
    #[serde(skip_serializing_if = "Option::is_none", rename = "itemID")]
    item_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<&'a str>,
    allow_unlock: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireDatabase {
    id: String,
    name: String,
    driver: String,
    host: String,
    port: u16,
    database: String,
    username: String,
    tls: String,
    password: Option<String>,
    ssh_host: Option<String>,
    ssh_port: Option<u16>,
    ssh_user: Option<String>,
    organization: Option<String>,
}

#[derive(Deserialize)]
struct WireSuggestion {
    id: String,
    name: String,
    #[serde(default)]
    username: String,
    /// Optional base64 PNG of the site's icon (Vault build 139 and later).
    #[serde(default)]
    icon: Option<String>,
}

#[derive(Deserialize)]
struct WireCredential {
    mode: String,
    username: Option<String>,
    password: Option<String>,
    code: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeReply {
    status: Option<String>,
    message: Option<String>,
    databases: Option<Vec<WireDatabase>>,
    database: Option<WireDatabase>,
    ssh_agent: Option<String>,
    suggestions: Option<Vec<WireSuggestion>>,
    #[serde(rename = "itemID")]
    item_id: Option<String>,
    credential: Option<WireCredential>,
}

/// Only the `id` of a reply frame, to check that it answers our request.
#[derive(Deserialize)]
struct ReplyId {
    id: Option<String>,
}

/// Which WebAuthn ceremony Vault runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasskeyMode {
    /// `navigator.credentials.create`.
    Create,
    /// `navigator.credentials.get`.
    Get,
}

impl PasskeyMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Create => "passkey-create",
            Self::Get => "passkey-get",
        }
    }
}

/// The `DOMException` a failed ceremony rejects with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PasskeyError {
    NotAllowed,
    InvalidState,
    Security,
    NotSupported,
    Abort,
}

impl PasskeyError {
    /// The `DOMException` name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::NotAllowed => "NotAllowedError",
            Self::InvalidState => "InvalidStateError",
            Self::Security => "SecurityError",
            Self::NotSupported => "NotSupportedError",
            Self::Abort => "AbortError",
        }
    }

    /// Maps a name Vault sent. A name Conn does not know is a refusal, as in the Chrome
    /// extension and Conn's Electron bridge.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "InvalidStateError" => Self::InvalidState,
            "SecurityError" => Self::Security,
            "NotSupportedError" => Self::NotSupported,
            "AbortError" => Self::Abort,
            _ => Self::NotAllowed,
        }
    }
}

/// Largest `url` Vault accepts in a passkey request.
pub const PASSKEY_URL_MAX_BYTES: usize = 8192;
/// Largest `options` string Vault accepts in a passkey request.
pub const PASSKEY_OPTIONS_MAX_BYTES: usize = 12_000;

/// Where the browser's page area sits on screen, so Vault opens its passkey panel at the area's
/// top-right corner instead of the top centre of the screen.
///
/// The rect is in AppKit's global screen coordinates, in points: the origin is the bottom-left
/// corner of the primary display, `y` grows upward, and `(x, y)` is the rect's bottom-left
/// corner. Retina scale does not apply: these are points, never pixels. Placement only: Vault
/// ignores it for every security decision, and drops a rect it cannot use.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PasskeyAnchor {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl PasskeyAnchor {
    /// No display comes near this. Vault refuses anything larger.
    pub const LIMIT: f64 = 100_000.0;

    /// The anchor, when every number is finite and sane and the size is positive.
    #[must_use]
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Option<Self> {
        let sane = [x, y, width, height]
            .iter()
            .all(|value| value.is_finite() && value.abs() <= Self::LIMIT);
        (sane && width > 0.0 && height > 0.0).then_some(Self {
            x,
            y,
            width,
            height,
        })
    }
}

/// A passkey request carries exactly these fields: Vault refuses any other. `anchor` is optional
/// and left out when Conn cannot say where its browser is. `conditional` is sent, as `true`, only
/// for a conditional `passkey-get`: an explicit request has no such field.
#[derive(Serialize)]
struct PasskeyBridgeRequest<'a> {
    version: u8,
    id: &'a str,
    kind: &'static str,
    mode: &'static str,
    url: &'a str,
    options: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    anchor: Option<PasskeyAnchor>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    conditional: bool,
}

#[derive(Deserialize)]
struct PasskeyReply {
    status: Option<String>,
    passkey: Option<String>,
    error: Option<String>,
}

/// Reads Vault's passkey reply: the credential JSON string on `ok`, else the error to reject with.
fn parse_passkey_reply(payload: &[u8]) -> Result<String, PasskeyError> {
    let reply: PasskeyReply =
        serde_json::from_slice(payload).map_err(|_| PasskeyError::NotAllowed)?;
    match reply.status.as_deref() {
        Some("ok") => {
            let passkey = reply.passkey.ok_or(PasskeyError::NotAllowed)?;
            // The page shim parses it: refuse anything that is not a JSON object.
            match serde_json::from_str::<serde_json::Value>(&passkey) {
                Ok(serde_json::Value::Object(_)) => Ok(passkey),
                _ => Err(PasskeyError::NotAllowed),
            }
        }
        Some("error") => Err(reply
            .error
            .as_deref()
            .map_or(PasskeyError::NotAllowed, PasskeyError::from_name)),
        _ => Err(PasskeyError::NotAllowed),
    }
}

fn parse_wire_database(wire: WireDatabase) -> Option<(VaultDatabase, Option<String>)> {
    let driver = match wire.driver.as_str() {
        "postgresql" | "pgsql" => VaultDatabaseDriver::Pgsql,
        "mysql" => VaultDatabaseDriver::Mysql,
        _ => return None,
    };
    let tls = match wire.tls.as_str() {
        "disabled" => VaultTls::Disabled,
        "required" => VaultTls::Required,
        "verify-ca" => VaultTls::VerifyCa,
        "verify-full" => VaultTls::VerifyFull,
        _ => return None,
    };
    let password = wire.password;
    let db = VaultDatabase {
        id: wire.id,
        name: wire.name,
        driver,
        host: wire.host,
        port: wire.port,
        database: wire.database,
        username: wire.username,
        tls,
        ssh_host: wire.ssh_host,
        ssh_port: wire.ssh_port,
        ssh_user: wire.ssh_user,
        organization: wire.organization,
    };
    Some((db, password))
}

fn failure_from_reply(reply: &BridgeReply) -> VaultError {
    if reply.status.as_deref() == Some("locked") {
        VaultError::locked()
    } else {
        VaultError::new(
            VaultErrorKind::Error,
            reply
                .message
                .clone()
                .unwrap_or_else(|| "Vault did not return the entry.".to_owned()),
        )
    }
}

/// Vault calls in flight across every [`VaultClient`] in the process.
static IN_FLIGHT: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(MAX_IN_FLIGHT)));

const INVALID_REPLY: &str = "Vault sent an invalid reply.";
const REFUSED: &str = "Vault refused the request. Update Vault, and use the signed Conn app.";
const UNAVAILABLE: &str = "Vault is unavailable on this Mac. Open or update Vault and try again.";
const TIMED_OUT: &str = "Vault did not answer in time.";
const INTERRUPTED: &str = "Vault stopped answering. Try again.";

/// Vault requests that may show Vault's own UI (an unlock prompt, Touch ID, a passkey panel) and
/// have not ended yet, across the process.
static INTERACTIVE: AtomicUsize = AtomicUsize::new(0);

/// How many Vault ceremonies (requests that may prompt the person) are in flight now. Conn's
/// idle-gated auto-reload never swaps the app under one.
#[must_use]
pub fn interactive_in_flight() -> usize {
    INTERACTIVE.load(Ordering::Acquire)
}

/// Counts one interactive request for as long as it lives, however its future ends.
struct InteractiveGuard;

impl InteractiveGuard {
    fn begin() -> Self {
        INTERACTIVE.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for InteractiveGuard {
    fn drop(&mut self) {
        INTERACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Client for the Vault Mac app.
///
/// Every call sends one request through the client's [`VaultTransport`] and waits for its one
/// reply. A call holds one of the process-wide [`MAX_IN_FLIGHT`] slots from the moment it asks
/// for one until it ends, however it ends: reply, error, deadline, or the caller dropping the
/// future. The deadline covers the wait for a slot as well as the exchange.
#[derive(Debug, Clone)]
pub struct VaultClient {
    transport: Arc<dyn VaultTransport>,
    timeout: Duration,
    slots: Arc<Semaphore>,
}

impl Default for VaultClient {
    fn default() -> Self {
        Self::new()
    }
}

impl VaultClient {
    /// Creates a client for the signed-in user's Vault app, reached through Vault's Connected
    /// Apps XPC service. Off macOS every call reports Vault as unavailable.
    #[must_use]
    pub fn new() -> Self {
        Self::with_transport(xpc::ConnectedAppsTransport::vault())
    }

    /// Creates a client that reaches Vault through `transport` (tests pass a fake).
    #[must_use]
    pub fn with_transport(transport: impl VaultTransport) -> Self {
        Self {
            transport: Arc::new(transport),
            timeout: INTERACTIVE_TIMEOUT,
            slots: Arc::clone(&IN_FLIGHT),
        }
    }

    /// Shortens the deadline of each call. It never exceeds [`INTERACTIVE_TIMEOUT`], and a request
    /// that never prompts uses the shorter of this and [`PASSIVE_TIMEOUT`].
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.min(INTERACTIVE_TIMEOUT);
        self
    }

    /// Gives this client (and its clones) its own [`MAX_IN_FLIGHT`] slots, so a test can count
    /// them without other tests' calls in the way.
    #[cfg(test)]
    fn with_own_slots(mut self) -> Self {
        self.slots = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
        self
    }

    /// Lists all Database entries in Vault (without passwords).
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] when Vault is unavailable, locked, refuses the caller, or errors.
    pub async fn list_databases(
        &self,
        allow_unlock: bool,
    ) -> Result<Vec<VaultDatabase>, VaultError> {
        let reply = self
            .send_request("database", "list-database", None, None, None, allow_unlock)
            .await?;
        if reply.status.as_deref() != Some("databases") {
            return Err(failure_from_reply(&reply));
        }
        let list = reply
            .databases
            .unwrap_or_default()
            .into_iter()
            .filter_map(|wire| parse_wire_database(wire).map(|(db, _)| db))
            .collect();
        Ok(list)
    }

    /// Fetches one Database entry with its password and optional Vault SSH agent socket.
    ///
    /// # Errors
    ///
    /// Returns [`VaultError`] when Vault is unavailable, locked, refuses the caller, or has no
    /// matching entry.
    pub async fn database_credential(
        &self,
        item_id: &str,
        allow_unlock: bool,
    ) -> Result<VaultDatabaseCredential, VaultError> {
        let reply = self
            .send_request(
                "database",
                "database-credential",
                Some(item_id),
                None,
                None,
                allow_unlock,
            )
            .await?;
        if reply.status.as_deref() != Some("ok") {
            return Err(failure_from_reply(&reply));
        }
        let ssh_agent = reply.ssh_agent.clone();
        let Some(wire) = reply.database else {
            return Err(VaultError::new(
                VaultErrorKind::Error,
                "Vault did not return the entry.",
            ));
        };
        let Some((database, Some(password))) = parse_wire_database(wire) else {
            return Err(VaultError::new(
                VaultErrorKind::Error,
                "Vault did not return the entry.",
            ));
        };
        Ok(VaultDatabaseCredential {
            database,
            password,
            ssh_agent,
        })
    }

    /// Queries whether Vault is currently unlocked without prompting.
    ///
    /// A status check never waits for Touch ID or a master password, so it is capped at
    /// [`PASSIVE_TIMEOUT`]. A Vault that never answers then ends in an error the caller can show
    /// and retry, rather than an endless "checking" state. An unreachable Vault reads as
    /// [`VaultLoginsStatus::Unavailable`].
    pub async fn login_status(&self) -> VaultLoginsResponse {
        match self
            .send_request("login", "status", None, None, None, false)
            .await
        {
            Ok(reply) => match reply.status.as_deref() {
                Some("unlocked") => VaultLoginsResponse {
                    status: VaultLoginsStatus::Ok,
                    items: Vec::new(),
                    error: None,
                },
                Some("locked" | "cancelled") => VaultLoginsResponse {
                    status: VaultLoginsStatus::Locked,
                    items: Vec::new(),
                    error: None,
                },
                _ => VaultLoginsResponse {
                    status: VaultLoginsStatus::Error,
                    items: Vec::new(),
                    error: Some(
                        "Vault did not return logins. Update Vault and try again.".to_owned(),
                    ),
                },
            },
            Err(err) => logins_error_response(err),
        }
    }

    /// Lists Vault login suggestions for an HTTPS page URL. Non-HTTPS URLs return an empty `ok`
    /// list without invoking Vault (matching `Logins.ts`).
    pub async fn list_logins(&self, url: &str, allow_unlock: bool) -> VaultLoginsResponse {
        if https_origin(url).is_none() {
            return VaultLoginsResponse {
                status: VaultLoginsStatus::Ok,
                items: Vec::new(),
                error: None,
            };
        }
        match self
            .send_request("login", "list-login", None, Some(url), None, allow_unlock)
            .await
        {
            Ok(reply) => match reply.status.as_deref() {
                Some("locked" | "cancelled") => VaultLoginsResponse {
                    status: VaultLoginsStatus::Locked,
                    items: Vec::new(),
                    error: None,
                },
                Some("suggestions") => {
                    let items = reply
                        .suggestions
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| VaultLoginItem {
                            id: s.id.to_ascii_lowercase(),
                            title: s.name,
                            username: if s.username.is_empty() {
                                None
                            } else {
                                Some(s.username)
                            },
                            source: "vault".to_owned(),
                            icon_png: s.icon.as_deref().and_then(decode_login_icon),
                        })
                        .collect();
                    VaultLoginsResponse {
                        status: VaultLoginsStatus::Ok,
                        items,
                        error: None,
                    }
                }
                _ => VaultLoginsResponse {
                    status: VaultLoginsStatus::Error,
                    items: Vec::new(),
                    error: Some(
                        "Vault did not return logins. Update Vault and try again.".to_owned(),
                    ),
                },
            },
            Err(err) => logins_error_response(err),
        }
    }

    /// Reads one selected login field for `page_url` after verifying `expected_origin`.
    pub async fn login_credential(
        &self,
        page_url: &str,
        expected_origin: &str,
        item_id: &str,
        field: VaultLoginField,
    ) -> VaultLoginFillLookup {
        if https_origin(expected_origin).is_none()
            || https_origin(page_url).as_deref() != Some(expected_origin)
        {
            return VaultLoginFillLookup::OriginMismatch;
        }
        let reply = match self
            .send_request(
                "login",
                "login-credential",
                Some(item_id),
                Some(page_url),
                Some(field.as_str()),
                true,
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => return VaultLoginFillLookup::ProviderUnavailable,
        };
        match reply.status.as_deref() {
            Some("item-not-found") => return VaultLoginFillLookup::ItemNotFound,
            Some("locked" | "cancelled") => return VaultLoginFillLookup::Denied,
            Some("ok") => {}
            _ => return VaultLoginFillLookup::InsertFailed,
        }
        if !reply
            .item_id
            .as_deref()
            .is_some_and(|got| got.eq_ignore_ascii_case(item_id))
        {
            return VaultLoginFillLookup::InsertFailed;
        }
        let Some(cred) = reply.credential else {
            return VaultLoginFillLookup::InsertFailed;
        };
        if cred.mode != field.as_str() {
            return VaultLoginFillLookup::InsertFailed;
        }
        let value = match field {
            VaultLoginField::Username => cred.username,
            VaultLoginField::Password => cred.password,
            VaultLoginField::Otp => cred.code,
        };
        match value {
            Some(v) if !v.is_empty() => VaultLoginFillLookup::Value(v),
            _ => VaultLoginFillLookup::NoValue,
        }
    }

    /// Runs one passkey ceremony in Vault, which is the authenticator.
    ///
    /// `url` is the page's exact HTTPS top-frame address and `options` the `{publicKey: …}` string
    /// in the Chrome extension's wire format. Both come from Conn, never from the page. Vault
    /// waits for a person (Touch ID), so the call waits as long as the client timeout allows.
    /// Ending the exchange with no reply (an older Vault) rejects with `NotAllowedError`, and so
    /// does every other failure to reach Vault. Dropping the future cancels the ceremony.
    ///
    /// `anchor` is where the browser's page area is on screen; Vault places its panel there.
    /// Pass `None` when it is unknown: Vault then opens the panel where it always did.
    ///
    /// `conditional` makes a `get` a passive offer: Vault answers `NotAllowedError` at once when it
    /// is locked or has no match, and else shows a panel that does not take the keyboard. The wait
    /// is as long as for an explicit ceremony, since a person may use that panel, but the offer
    /// does not count in [`interactive_in_flight`]: a login page left open must not hold up Conn's
    /// idle work. A conditional `create` is refused with `NotSupportedError`.
    ///
    /// # Errors
    ///
    /// Returns the [`PasskeyError`] the page's promise rejects with.
    pub async fn passkey(
        &self,
        mode: PasskeyMode,
        url: &str,
        options: &str,
        anchor: Option<PasskeyAnchor>,
        conditional: bool,
    ) -> Result<String, PasskeyError> {
        if https_origin(url).is_none() || url.len() > PASSKEY_URL_MAX_BYTES {
            return Err(PasskeyError::Security);
        }
        if options.is_empty() || options.len() > PASSKEY_OPTIONS_MAX_BYTES {
            return Err(PasskeyError::NotSupported);
        }
        if conditional && mode == PasskeyMode::Create {
            return Err(PasskeyError::NotSupported);
        }
        let _ceremony = (!conditional).then(InteractiveGuard::begin);
        let request_id = next_request_id();
        let body = serde_json::to_vec(&PasskeyBridgeRequest {
            version: 1,
            id: &request_id,
            kind: "passkey",
            mode: mode.as_str(),
            url,
            options,
            // Re-checked here, so a caller that built the struct by hand cannot send a bad rect.
            anchor: anchor.and_then(|a| PasskeyAnchor::new(a.x, a.y, a.width, a.height)),
            conditional,
        })
        .map_err(|_| PasskeyError::NotSupported)?;
        let payload = self
            .call(VaultRequestFrame::new(request_id, body), self.timeout)
            .await
            .map_err(|_| PasskeyError::NotAllowed)?;
        parse_passkey_reply(&payload)
    }

    async fn send_request(
        &self,
        kind: &str,
        mode: &str,
        item_id: Option<&str>,
        url: Option<&str>,
        field: Option<&str>,
        allow_unlock: bool,
    ) -> Result<BridgeReply, VaultError> {
        let request_id = next_request_id();
        let payload = BridgeRequest {
            version: 1,
            id: request_id.clone(),
            kind,
            mode,
            item_id,
            url,
            field,
            allow_unlock,
        };
        // A request that may unlock may prompt the person.
        let _ceremony = allow_unlock.then(InteractiveGuard::begin);
        let body = serde_json::to_vec(&payload)
            .map_err(|_| VaultError::new(VaultErrorKind::Error, "Vault request is invalid."))?;
        // One deadline per request: human-length when Vault may prompt, short when it never does.
        let deadline = if allow_unlock {
            self.timeout
        } else {
            self.timeout.min(PASSIVE_TIMEOUT)
        };
        let payload = self
            .call(VaultRequestFrame::new(request_id, body), deadline)
            .await?;
        serde_json::from_slice(&payload)
            .map_err(|_| VaultError::new(VaultErrorKind::Error, INVALID_REPLY))
    }

    /// Runs one exchange within `deadline` and the shared in-flight limit, and returns the reply
    /// payload once it is known to answer `request`.
    ///
    /// The call settles exactly once: its outcome is this future's output. The slot and the
    /// transport's exchange live inside the future, so a deadline or a dropped caller releases
    /// both at once, and the transport cancels its exchange.
    async fn call(
        &self,
        request: VaultRequestFrame,
        deadline: Duration,
    ) -> Result<Vec<u8>, VaultError> {
        if request.payload().len() > MAX_FRAME {
            return Err(VaultError::new(
                VaultErrorKind::Error,
                "Vault request is too large.",
            ));
        }
        let request_id = request.id().to_owned();
        let exchange = async {
            let _slot = Arc::clone(&self.slots)
                .acquire_owned()
                .await
                .map_err(|_| VaultError::unavailable(UNAVAILABLE))?;
            self.transport
                .exchange(request)
                .await
                .map_err(error_from_transport)
        };
        let payload = tokio::time::timeout(deadline, exchange)
            .await
            .map_err(|_| VaultError::new(VaultErrorKind::Error, TIMED_OUT))??;
        if payload.is_empty() || payload.len() > MAX_FRAME {
            return Err(VaultError::new(VaultErrorKind::Error, INVALID_REPLY));
        }
        let reply: ReplyId = serde_json::from_slice(&payload)
            .map_err(|_| VaultError::new(VaultErrorKind::Error, INVALID_REPLY))?;
        if reply.id.as_deref() != Some(request_id.as_str()) {
            return Err(VaultError::new(VaultErrorKind::Error, INVALID_REPLY));
        }
        Ok(payload)
    }
}

fn error_from_transport(error: TransportError) -> VaultError {
    match error {
        TransportError::Unavailable => VaultError::unavailable(UNAVAILABLE),
        TransportError::Refused => VaultError::new(VaultErrorKind::Error, REFUSED),
        TransportError::Interrupted => VaultError::new(VaultErrorKind::Error, INTERRUPTED),
    }
}

fn next_request_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0u128, |d| d.as_nanos());
    let hi = (nanos as u64) ^ (u64::from(std::process::id()) << 32);
    let lo = ((nanos >> 64) as u64) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!(
        "{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}",
        (hi >> 32) as u32,
        ((hi >> 16) & 0xFFFF) as u16,
        (hi & 0x0FFF) as u16,
        ((lo >> 48) & 0x3FFF) | 0x8000,
        lo & 0x0000_FFFF_FFFF_FFFF,
    )
}

fn logins_error_response(error: VaultError) -> VaultLoginsResponse {
    let status = match error.kind {
        VaultErrorKind::Locked => VaultLoginsStatus::Locked,
        VaultErrorKind::Unavailable => VaultLoginsStatus::Unavailable,
        VaultErrorKind::Error => VaultLoginsStatus::Error,
    };
    let msg = if error.kind == VaultErrorKind::Unavailable {
        UNAVAILABLE.to_owned()
    } else {
        "Vault could not answer. Open or update Vault and try again.".to_owned()
    };
    VaultLoginsResponse {
        status,
        items: Vec::new(),
        error: Some(msg),
    }
}

#[cfg(test)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "tests assert expected Vault frames and use ? for setup"
)]
mod tests;
