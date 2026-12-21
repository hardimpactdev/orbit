//! The answers' wire types. Field order, `null`s and absent fields follow the Gateway's bodies:
//! a required field that may be `null` is an `Option` that is always written and must be present
//! to read; an optional field is skipped when absent. Unknown fields are ignored on read.
//!
//! With the `schema` feature each type also derives its JSON Schema, which
//! `orbit-gateway-openapi` publishes as the document's component of the same shape. The doc
//! comments are the published descriptions; `schemars` attributes add only what the Rust type
//! cannot say: the component name, a string's `format`, and that an optional field, when sent,
//! is never `null`.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use crate::{ErrorCode, Operation};

/// A required field whose value may be `null`: present on the wire, unlike a plain `Option`.
fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

/// A required field of any JSON value, `null` included: present on the wire. Without it a missing
/// `serde_json::Value` would read as `null`.
fn present<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer)
}

/// The calling node's held bearer session for a Conn Server.
// Its `Debug` hides the token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "ConnHeldSession"))]
pub struct HeldSession {
    /// Conn Server environment identifier.
    pub environment_id: String,
    /// Direct URL of the Instance's Conn Server.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "uri")))]
    pub url: String,
    /// Authentication scheme for `access_token`.
    pub token_type: TokenType,
    /// Held bearer token presented directly to `url`. Returned with `Cache-Control: no-store`.
    pub access_token: String,
    /// UTC expiry timestamp, or null for a session that lasts until it is revoked.
    #[serde(deserialize_with = "nullable")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub expires_at: Option<String>,
}

impl fmt::Debug for HeldSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldSession")
            .field("environment_id", &self.environment_id)
            .field("url", &self.url)
            .field("token_type", &self.token_type)
            .field("access_token", &"[REDACTED]")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// The scheme of a held session's token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TokenType {
    /// `Bearer`
    Bearer,
}

/// An Operation as the Gateway shows it, with its redacted public input.
// The Gateway removes internal fields from `input` and redacts secret patterns in its strings
// before it answers; this type carries what it sent. `input` and `result` are whatever the
// Operation's kind stores (an object for most kinds, but a `node.action` may store any JSON
// value), so a reader of one kind checks their shape itself, as Conn's held-session read does for
// `conn.session_hold`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "Operation"))]
pub struct OperationRecord {
    /// Operation UUID.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "uuid")))]
    pub id: String,
    /// Target node name, or `*` for a `node.converge` over several nodes.
    pub node: String,
    /// Operation kind, such as `node.add`, `node.remove`, `node.agent_remove`, `node.converge`, `node.action`,
    /// `node.role_add`, `node.role_remove`, `instance.create`, `instance.destroy`,
    /// `instance.deploy`, `instance.clone`, `instance.rollback`, `instance.sync_environment`,
    /// `process.create`, `process.start`, `process.stop`, `process.restart`, `process.destroy`,
    /// `process.install_instance_definitions`, `route.create`, `route.target_set`,
    /// `route.destroy`, `route.caddy_converge`, `database_server.create`, `database.create`,
    /// `database.destroy`, `database_user.create`, `websocket.app_create`,
    /// `websocket.app_destroy`, `tool.install`, `tool.update`, `tool.remove`, `tool.converge`,
    /// `tool.apt_repository_add`, `tool.apt_repository_remove`, `conn.session_hold`, or
    /// `conn.pairing_revoke`.
    pub kind: String,
    /// Public input parameters for the Operation with internal fields removed and secret patterns
    /// in string values redacted to `[REDACTED]`. `operation:show` returns a compact view keeping
    /// only scalars (`null`, booleans, numbers) and strings up to 512 bytes; `202 Accepted`
    /// responses return the full public input. An object for most kinds; a `node.action` may
    /// carry any JSON value.
    #[serde(deserialize_with = "present")]
    pub input: Value,
    /// Operation lifecycle status.
    pub status: OperationStatus,
    /// Result payload once finished, or null. Its shape depends on the kind: an object for most
    /// kinds, while a `node.action` (such as `instance.destroy`'s teardown report, an array) may
    /// answer any JSON value.
    #[serde(deserialize_with = "present")]
    pub result: Value,
    /// Error message if the Operation failed, or null.
    #[serde(deserialize_with = "nullable")]
    pub error: Option<String>,
    /// Stable code of the failure, such as `conn.environment_asleep`, if the Operation failed, or
    /// null. Branch on this code, not on `error`.
    #[serde(deserialize_with = "nullable")]
    pub error_code: Option<String>,
    /// UTC timestamp when the Operation was created.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub created_at: String,
    /// UTC timestamp when the Operation finished, or null while running.
    #[serde(deserialize_with = "nullable")]
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub finished_at: Option<String>,
    /// Seconds to wait before polling again while running (starts at 2 seconds, grows by 1 every
    /// 10 seconds after the first 10 seconds, capped at 15 seconds), or null once finished.
    #[serde(deserialize_with = "nullable")]
    pub poll_after_seconds: Option<u64>,
    /// Shown by `operation:show`: the phases of a whole action as the node reported them, in the
    /// order they started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Vec<ProgressPhase>"))]
    pub progress: Option<Vec<ProgressPhase>>,
}

/// Operation lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum OperationStatus {
    /// Recorded, not yet started.
    Queued,
    /// Running.
    Running,
    /// Finished successfully.
    Succeeded,
    /// Finished with an error.
    Failed,
    /// Cancelled.
    Cancelled,
}

/// One phase of a whole action, as the node reported it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub struct ProgressPhase {
    /// The phase name.
    pub phase: String,
    /// The phase's state as the node reported it, such as `running`, `done`, `skipped`, `failed`,
    /// `interrupted` or `cancelled`. A node may report others; treat an unknown state as
    /// unknown, not as an end.
    pub state: String,
    /// Seconds the phase took, or null while it runs.
    #[serde(deserialize_with = "nullable")]
    pub seconds: Option<f64>,
}

/// The calling node and the Conn profile it is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ConnMe {
    /// The calling node.
    pub name: String,
    /// The Conn profile the node is bound to, or null before it binds.
    #[serde(deserialize_with = "nullable")]
    pub profile: Option<BoundProfile>,
}

/// The Instance that serves an exact host name, as `instance:resolve` answers it: its ID and nothing else.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct InstanceResolution {
    /// Numeric ID of the active Instance whose published Route binds the host name.
    pub instance_id: i64,
}

/// A Remote Control connect token, as `remote-control:token` answers it. The token's format and claims are
/// `orbit_proto::remote_control`'s.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct RemoteControlToken {
    /// The signed connect token: `base64url(claims JSON).base64url(ed25519 signature)`, unpadded. Single use.
    pub token: String,
    /// When the token expires, Unix seconds: 60 seconds after it was issued.
    pub expires_at: i64,
    /// Where the viewer connects: the private route on the Instance's node, `http://<node private address>:<Remote
    /// Control port>`.
    pub url: String,
}

impl std::fmt::Debug for RemoteControlToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteControlToken")
            .field("token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("url", &self.url)
            .finish()
    }
}

/// The Project and Instance that own a path in an Orbit Instance's Conn environment, as `project:destination:resolve`
/// answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ProjectDestination {
    /// Numeric ID of the Instance's Project.
    pub project_id: i64,
    /// The Project's slug.
    pub project_slug: String,
    /// Numeric ID of the active Instance that holds the Conn environment.
    pub instance_id: i64,
    /// The Instance's root, else the Project's root: a path relative to `/srv/workspace`, or null when neither sets one.
    #[serde(deserialize_with = "nullable")]
    pub effective_root: Option<String>,
}

/// A Conn profile as a bound node sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub struct BoundProfile {
    /// Profile ID.
    pub id: i64,
    /// Profile name.
    pub name: String,
    /// The settings document's version.
    pub settings_version: i64,
    /// UTC timestamp of the profile's last change.
    #[cfg_attr(feature = "schema", schemars(extend("format" = "date-time")))]
    pub updated_at: String,
}

/// The Gateway's error body, `{"error": {...}}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "ErrorResponse"))]
pub struct ErrorBody {
    /// The refusal. Branch on its `code`.
    pub error: ErrorDetail,
}

/// A refusal's code, message and optional details.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub struct ErrorDetail {
    /// Machine-readable error code.
    pub code: String,
    /// Human-readable error description.
    pub message: String,
    /// Optional structured fields describing a refusal: for `validation.failed`, maps each invalid
    /// field name to an array of error messages; for extension conflicts, names `extension` and
    /// `dependency` or `required_by`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(with = "Map<String, Value>"))]
    pub details: Option<Map<String, Value>>,
}

/// A decoded answer: a documented success or a documented refusal.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply<T> {
    /// A success.
    Answer(T),
    /// A documented refusal, with the code it matched and the body as sent.
    Refusal(&'static ErrorCode, ErrorBody),
}

/// Why an answer is not one the operation documents.
#[derive(Debug)]
pub enum DecodeError {
    /// The operation documents no answer with this status.
    UndocumentedStatus(u16),
    /// The status documents no refusal with this code.
    UndocumentedCode(u16, String),
    /// The body does not have the documented shape.
    Body(u16, serde_json::Error),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndocumentedStatus(status) => write!(f, "undocumented status {status}"),
            Self::UndocumentedCode(status, code) => {
                write!(f, "undocumented code {code} for status {status}")
            }
            Self::Body(status, error) => write!(f, "status {status}: {error}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Body(_, error) => Some(error),
            _ => None,
        }
    }
}

// `{"data": ...}`. As a schema, `<T>Envelope` (`OperationEnvelope`).
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(rename = "{T}Envelope"))]
pub(crate) struct Data<T> {
    pub(crate) data: T,
}

/// `{"data": value}`.
pub(crate) fn data<T: Serialize>(value: &T) -> Value {
    // A derived `Serialize` of these wire types cannot fail.
    serde_json::to_value(Data { data: value }).unwrap_or(Value::Null)
}

/// The `data` of a `{"data": ...}` body.
pub(crate) fn data_of<T: DeserializeOwned>(status: u16, bytes: &[u8]) -> Result<T, DecodeError> {
    serde_json::from_slice::<Data<T>>(bytes)
        .map(|d| d.data)
        .map_err(|e| DecodeError::Body(status, e))
}

/// Reads a documented success with `success`, or a documented refusal.
pub(crate) fn decode<T>(
    op: &Operation,
    status: u16,
    body: &[u8],
    success: impl FnOnce(u16, &[u8]) -> Result<T, DecodeError>,
) -> Result<Reply<T>, DecodeError> {
    let response = op
        .response(status)
        .ok_or(DecodeError::UndocumentedStatus(status))?;
    if response.is_success() {
        return success(status, body).map(Reply::Answer);
    }
    let error: ErrorBody =
        serde_json::from_slice(body).map_err(|e| DecodeError::Body(status, e))?;
    let code = op
        .refusal(status, &error.error.code)
        .ok_or_else(|| DecodeError::UndocumentedCode(status, error.error.code.clone()))?;
    Ok(Reply::Refusal(code, error))
}
