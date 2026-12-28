//! Orbit web panels the iPhone may offer, projected from a profile's `panels` section, and the
//! panel bridge those pages call.
//!
//! Mobile is an opt-in: a row reaches the phone only when it lists `mobile` in `platforms` and
//! carries the numeric `orbitProjectId` of its source Orbit Project. Legacy slug-only rows and
//! rows without platforms stay desktop-only.
//!
//! The panel bridge ([`PanelBridge`]) runs one bounded request for a page under the shared `2P-2`
//! guard ([`conn_orbit::panels::bridge_guard`]): the request is bound to the panel's registration
//! ID, the current profile, the route the registration selects and the page's committed origin.
//! Only the status, an allowlist of response headers and the body come back. The Hub's
//! answers about this device, held sessions, cookies, authorization headers and transport errors
//! stay in Rust.
//!
//! A page's host actions ([`FfiPanelHostAction`], such as `openTaskAgent`) never reach the relay.
//! [`check_host_action`] and the same binding as a request ([`bind_registration`]) authorize one
//! before the iPhone acts on it natively; an action carries only IDs, never a credential.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use conn_orbit::panels::bridge_guard::{
    BindingRefusal, HubIdentity, Screening, bridge_http_client, check_binding,
    is_hub_alias_refusal, is_routing_header, screen_destination,
};
use conn_orbit::{OrbitPanelDescriptor, OrbitPanelPlatform, OrbitProfileSettings};

/// One Orbit-hosted web panel the iPhone may offer.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiOrbitPanel {
    pub id: String,
    pub name: String,
    pub icon: Option<String>,
    /// Route to load: the active preview route when one is set, else the default `url`.
    pub url: String,
    /// True when `url` is a preview route rather than the panel's default.
    pub preview_active: bool,
    /// API slug of the source Orbit Project, when the row names one.
    pub orbit_project: Option<String>,
    /// Numeric ID of the source Orbit Project.
    pub orbit_project_id: i64,
    pub needs_project: bool,
}

impl FfiOrbitPanel {
    fn eligible(panel: OrbitPanelDescriptor) -> Option<Self> {
        if !panel.supports_platform(OrbitPanelPlatform::Mobile) {
            return None;
        }
        Some(Self {
            url: panel.effective_url().to_owned(),
            preview_active: panel.is_preview_active(),
            orbit_project_id: panel.orbit_project_id?,
            id: panel.id,
            name: panel.name,
            icon: panel.icon,
            orbit_project: panel.orbit_project,
            needs_project: panel.needs_project,
        })
    }
}

/// The enabled Orbit panels of `settings` that opt in to mobile, in profile order. An unreadable
/// `panels` section yields none.
pub(crate) fn mobile_panels(settings: &OrbitProfileSettings) -> Vec<FfiOrbitPanel> {
    let Ok(Some(section)) = settings.profile_panels() else {
        return Vec::new();
    };
    section
        .orbit_descriptors()
        .into_iter()
        .filter_map(FfiOrbitPanel::eligible)
        .collect()
}

// ─── Panel bridge ─────────────────────────────────────────────────────────────────────────────

/// Longest request URL the bridge sends.
pub(crate) const MAX_BRIDGE_URL_CHARS: usize = 16_384;
/// Most request headers the bridge sends.
pub(crate) const MAX_BRIDGE_HEADERS: usize = 64;
/// Longest request header name or value.
pub(crate) const MAX_BRIDGE_HEADER_BYTES: usize = 8 * 1024;
/// Largest request body the bridge sends.
pub(crate) const MAX_BRIDGE_REQUEST_BODY: usize = 4 * 1024 * 1024;
/// Largest response body the bridge returns; the rest is dropped and `truncated` is set.
pub(crate) const MAX_BRIDGE_RESPONSE_BODY: usize = 8 * 1024 * 1024;
/// Request timeout when the page names none.
pub(crate) const DEFAULT_BRIDGE_TIMEOUT_MS: u64 = 30_000;
/// Longest timeout a page may ask for.
pub(crate) const MAX_BRIDGE_TIMEOUT_MS: u64 = 120_000;

/// Response headers a page gets back. Every other header (cookies, authentication challenges,
/// anything a server or proxy adds about this device) stays in Rust.
const RETURNED_RESPONSE_HEADERS: [&str; 14] = [
    "cache-control",
    "content-disposition",
    "content-encoding",
    "content-language",
    "content-length",
    "content-type",
    "date",
    "etag",
    "expires",
    "last-modified",
    "link",
    "location",
    "retry-after",
    "vary",
];

/// One request or response header.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPanelBridgeHeader {
    pub name: String,
    pub value: String,
}

/// One request a panel page asks the bridge to send.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPanelBridgeRequest {
    /// The panel's registration ID (`FfiOrbitPanel::id`).
    pub registration_id: String,
    /// The profile the panel list came from; the bridge refuses once another profile is bound.
    pub profile_id: i64,
    /// The route the page was loaded at (`FfiOrbitPanel::url`).
    pub route: String,
    /// The origin the web view committed for the page (`scheme://host[:port]`).
    pub committed_origin: String,
    /// 1 to 16 ASCII letters; sent upper-cased.
    pub method: String,
    /// An absolute `http` or `https` URL.
    pub url: String,
    pub headers: Vec<FfiPanelBridgeHeader>,
    /// Ignored for GET and HEAD.
    pub body: Option<Vec<u8>>,
    /// 1 to [`MAX_BRIDGE_TIMEOUT_MS`]; [`DEFAULT_BRIDGE_TIMEOUT_MS`] when unset.
    pub timeout_ms: Option<u64>,
}

/// What a page gets back: no cookies, credentials or transport details.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPanelBridgeResponse {
    pub status: u16,
    pub status_text: String,
    /// Lower-case names from the returned-header allowlist, sorted.
    pub headers: Vec<FfiPanelBridgeHeader>,
    pub body: Vec<u8>,
    /// True when the server sent more than [`MAX_BRIDGE_RESPONSE_BODY`] bytes.
    pub truncated: bool,
}

/// Why the bridge sent nothing or got no answer. Messages are written here, never copied from a
/// transport error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiPanelBridgeError {
    /// The request is outside the bridge's bounds.
    #[error("invalid panel bridge request: {message}")]
    InvalidRequest { message: String },
    /// The bound profile lists no mobile panel with this registration ID.
    #[error("this panel is not registered for this profile")]
    NotRegistered,
    /// Another profile (or none) is bound to this device now.
    #[error("the bound profile changed; reload the panels")]
    ProfileChanged,
    /// The grant, numeric source, selected route or origin check refused the page.
    #[error("{message}")]
    BindingRefused { message: String },
    /// The request names a Hub endpoint whose answer can carry a credential.
    #[error("Conn does not relay the Orbit Hub endpoint {operation} to a panel")]
    HubCredentialRefused { operation: String },
    /// A host name other than the Hub's own resolves to a Hub address.
    #[error("{message}")]
    HubAliasRefused { message: String },
    #[error("the request timed out")]
    Timeout,
    #[error("the server could not be reached")]
    Unreachable,
    /// Orbit could not be asked which panels this profile registers.
    #[error("Orbit is unavailable; try again")]
    Unavailable,
    #[error("connection closed")]
    Closed,
}

impl From<BindingRefusal> for FfiPanelBridgeError {
    fn from(refusal: BindingRefusal) -> Self {
        Self::BindingRefused {
            message: refusal.to_string(),
        }
    }
}

fn invalid(message: impl Into<String>) -> FfiPanelBridgeError {
    FfiPanelBridgeError::InvalidRequest {
        message: message.into(),
    }
}

/// Checks the request's own bounds before anything is read or sent.
pub(crate) fn check_request_bounds(
    request: &FfiPanelBridgeRequest,
) -> Result<(), FfiPanelBridgeError> {
    if request.registration_id.trim().is_empty() {
        return Err(invalid("name the panel's registration ID"));
    }
    if !(1..=16).contains(&request.method.len())
        || !request
            .method
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic())
    {
        return Err(invalid("use a method of 1 to 16 letters"));
    }
    if request.url.chars().count() > MAX_BRIDGE_URL_CHARS {
        return Err(invalid(format!(
            "the URL is longer than {MAX_BRIDGE_URL_CHARS} characters"
        )));
    }
    let url = url::Url::parse(request.url.trim()).map_err(|_| invalid("use an absolute URL"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        return Err(invalid("only http and https URLs can be sent"));
    }
    if request.headers.len() > MAX_BRIDGE_HEADERS {
        return Err(invalid(format!(
            "send at most {MAX_BRIDGE_HEADERS} headers"
        )));
    }
    if request.headers.iter().any(|header| {
        header.name.len() > MAX_BRIDGE_HEADER_BYTES || header.value.len() > MAX_BRIDGE_HEADER_BYTES
    }) {
        return Err(invalid(format!(
            "header names and values are limited to {MAX_BRIDGE_HEADER_BYTES} bytes"
        )));
    }
    if request
        .body
        .as_ref()
        .is_some_and(|body| body.len() > MAX_BRIDGE_REQUEST_BODY)
    {
        return Err(invalid(format!(
            "the body is larger than {MAX_BRIDGE_REQUEST_BODY} bytes"
        )));
    }
    if let Some(timeout) = request.timeout_ms
        && !(1..=MAX_BRIDGE_TIMEOUT_MS).contains(&timeout)
    {
        return Err(invalid(format!(
            "the timeout must be between 1 and {MAX_BRIDGE_TIMEOUT_MS} ms"
        )));
    }
    Ok(())
}

/// The mobile panel `registration_id` names in `settings`, bound to the page's route and
/// committed origin under the shared guard.
pub(crate) fn bind_panel(
    settings: &OrbitProfileSettings,
    request: &FfiPanelBridgeRequest,
) -> Result<(), FfiPanelBridgeError> {
    bind_registration(
        settings,
        &request.registration_id,
        &request.route,
        &request.committed_origin,
    )
}

/// The mobile panel `registration_id` names in `settings`, bound to `route` and
/// `committed_origin` under the shared guard: it must hold the bridge grant (`api.send`), name
/// its numeric source Project, still select `route` and be at its registered origin.
pub(crate) fn bind_registration(
    settings: &OrbitProfileSettings,
    registration_id: &str,
    route: &str,
    committed_origin: &str,
) -> Result<(), FfiPanelBridgeError> {
    let Ok(Some(section)) = settings.profile_panels() else {
        return Err(FfiPanelBridgeError::NotRegistered);
    };
    let panel = section
        .orbit_descriptors()
        .into_iter()
        .find(|panel| {
            panel.id == registration_id.trim()
                && panel.supports_platform(OrbitPanelPlatform::Mobile)
        })
        .ok_or(FfiPanelBridgeError::NotRegistered)?;
    check_binding(&panel, route, committed_origin.trim())?;
    Ok(())
}

// ─── Host actions ─────────────────────────────────────────────────────────────────────────────

/// Longest environment or thread ID a host action names.
pub(crate) const MAX_HOST_ACTION_ID_BYTES: usize = 256;
/// Longest agent label a host action carries.
pub(crate) const MAX_HOST_ACTION_LABEL_CHARS: usize = 200;

/// A native action a granted panel page asks the iPhone host for. The names and fields match
/// Desktop's `HostPanelAction`, so one hosted panel speaks to both hosts.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiPanelHostAction {
    /// Open the native thread `thread_id` of the Orbit environment `environment_id`
    /// (`openTaskAgent`). `task_id` and `agent_label` are display context only.
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
        task_id: Option<i64>,
        agent_label: Option<String>,
    },
}

/// A host action and the binding of the page that sent it, as for [`FfiPanelBridgeRequest`].
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiPanelHostActionRequest {
    /// The panel's registration ID (`FfiOrbitPanel::id`).
    pub registration_id: String,
    /// The profile the panel list came from; refused once another profile is bound.
    pub profile_id: i64,
    /// The route the page was loaded at (`FfiOrbitPanel::url`).
    pub route: String,
    /// The origin the web view committed for the page (`scheme://host[:port]`).
    pub committed_origin: String,
    pub action: FfiPanelHostAction,
}

/// Whether `id` is an environment or thread ID a host action may name: 1 to
/// [`MAX_HOST_ACTION_ID_BYTES`] ASCII letters, digits, `-`, `_`, `.` or `:`, nothing around it.
fn is_host_action_id(id: &str) -> bool {
    (1..=MAX_HOST_ACTION_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

/// Checks a host action's own fields before anything is read.
pub(crate) fn check_host_action(
    request: &FfiPanelHostActionRequest,
) -> Result<(), FfiPanelBridgeError> {
    if request.registration_id.trim().is_empty() {
        return Err(invalid("name the panel's registration ID"));
    }
    match &request.action {
        FfiPanelHostAction::OpenTaskAgent {
            environment_id,
            thread_id,
            task_id,
            agent_label,
        } => {
            if !is_host_action_id(environment_id) || !is_host_action_id(thread_id) {
                return Err(invalid("environmentId and threadId must be Conn IDs"));
            }
            if task_id.is_some_and(|id| id < 1) {
                return Err(invalid("taskId must be a positive integer"));
            }
            if agent_label.as_deref().is_some_and(|label| {
                label.trim().is_empty() || label.chars().count() > MAX_HOST_ACTION_LABEL_CHARS
            }) {
                return Err(invalid(format!(
                    "agentLabel must be 1 to {MAX_HOST_ACTION_LABEL_CHARS} characters"
                )));
            }
        }
    }
    Ok(())
}

/// The iPhone's panel bridge: the Hub's identity and the guarded client it relays with.
pub(crate) struct PanelBridge {
    hub: Arc<HubIdentity>,
    http: OnceLock<Result<reqwest::Client, String>>,
}

impl PanelBridge {
    pub(crate) fn new(hub: HubIdentity) -> Self {
        Self {
            hub: Arc::new(hub),
            http: OnceLock::new(),
        }
    }

    /// Screens and sends a request that [`check_request_bounds`] and [`bind_panel`] passed.
    pub(crate) async fn relay(
        &self,
        request: FfiPanelBridgeRequest,
    ) -> Result<FfiPanelBridgeResponse, FfiPanelBridgeError> {
        let mut headers: Vec<(String, String)> = request
            .headers
            .into_iter()
            .map(|header| (header.name.trim().to_owned(), header.value))
            .filter(|(name, _)| !name.is_empty())
            .collect();
        let screening = screen_destination(
            &request.url,
            headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
            &self.hub,
        )
        .await;
        if let Screening::Hub(verdict) = screening {
            verdict.map_err(|refusal| FfiPanelBridgeError::HubCredentialRefused {
                operation: refusal.operation.to_owned(),
            })?;
            headers.retain(|(name, _)| !is_routing_header(name));
        }

        let http = self
            .http
            .get_or_init(|| bridge_http_client(&self.hub))
            .as_ref()
            .map_err(|_| FfiPanelBridgeError::Unavailable)?;
        let url =
            url::Url::parse(request.url.trim()).map_err(|_| invalid("use an absolute URL"))?;
        let method_name = request.method.to_ascii_uppercase();
        let method = reqwest::Method::from_bytes(method_name.as_bytes())
            .map_err(|_| invalid("use a method of 1 to 16 letters"))?;
        let mut header_map = reqwest::header::HeaderMap::new();
        for (name, value) in &headers {
            let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| invalid(format!("invalid header name \"{name}\"")))?;
            let value =
                reqwest::header::HeaderValue::from_str(value.trim_matches([' ', '\t', '\n', '\r']))
                    .map_err(|_| invalid(format!("invalid value for header \"{name}\"")))?;
            header_map.append(name, value);
        }
        let timeout =
            Duration::from_millis(request.timeout_ms.unwrap_or(DEFAULT_BRIDGE_TIMEOUT_MS));
        let mut builder = http
            .request(method, url)
            .headers(header_map)
            .timeout(timeout);
        if let (false, Some(body)) = (matches!(method_name.as_str(), "GET" | "HEAD"), request.body)
        {
            builder = builder.body(body);
        }

        let result = async {
            let mut response = builder.send().await?;
            let mut body = Vec::new();
            let mut truncated = false;
            while let Some(chunk) = response.chunk().await? {
                let room = MAX_BRIDGE_RESPONSE_BODY.saturating_sub(body.len());
                truncated |= chunk.len() > room;
                body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok::<_, reqwest::Error>((response, body, truncated))
        }
        .await;
        match result {
            Ok((response, body, truncated)) => Ok(FfiPanelBridgeResponse {
                status: response.status().as_u16(),
                status_text: response
                    .status()
                    .canonical_reason()
                    .unwrap_or_default()
                    .to_owned(),
                headers: returned_headers(response.headers()),
                body,
                truncated,
            }),
            Err(error) if error.is_timeout() => Err(FfiPanelBridgeError::Timeout),
            Err(error) if is_hub_alias_refusal(&error) => {
                Err(FfiPanelBridgeError::HubAliasRefused {
                    message: format!(
                        "That host resolves to the Orbit Hub. Send Hub requests to {}.",
                        self.hub.display_name()
                    ),
                })
            }
            Err(_) => Err(FfiPanelBridgeError::Unreachable),
        }
    }
}

/// The allowlisted response headers, lower-case and sorted, repeated values joined with `, `.
fn returned_headers(map: &reqwest::header::HeaderMap) -> Vec<FfiPanelBridgeHeader> {
    RETURNED_RESPONSE_HEADERS
        .iter()
        .filter_map(|name| {
            let values: Vec<String> = map
                .get_all(*name)
                .iter()
                .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
                .collect();
            (!values.is_empty()).then(|| FfiPanelBridgeHeader {
                name: (*name).to_owned(),
                value: values.join(", "),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::*;

    fn settings(items: &Value) -> OrbitProfileSettings {
        let mut document = Map::new();
        document.insert("panels".to_owned(), json!({ "schema": 2, "items": items }));
        OrbitProfileSettings {
            profile_id: 7,
            version: 1,
            workspaces: Vec::new(),
            updated_at: "now".to_owned(),
            document,
            panels_json: None,
            sections: None,
        }
    }

    #[test]
    fn eligible_panels_project_only_mobile_opt_in_rows() {
        let settings = settings(&json!([
            // A stale `builtin` row is an unknown driver, never an Orbit panel, even with a URL.
            { "id": "files", "driver": "builtin", "url": "https://files.orbit",
              "platforms": ["mobile"], "orbitProjectId": 3 },
            // Legacy slug-only row: desktop-only even though it lists mobile.
            { "id": "legacy", "driver": "orbit", "name": "Legacy", "url": "https://legacy.orbit",
              "orbitProject": "orbit", "platforms": ["desktop", "mobile"] },
            // A numeric ID without the opt-in stays desktop-only.
            { "id": "desk", "driver": "orbit", "name": "Desk", "url": "https://desk.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3 },
            { "id": "unknown", "driver": "orbit", "name": "Unknown", "url": "https://unknown.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "platforms": ["watch"] },
            { "id": "off", "driver": "orbit", "name": "Off", "url": "https://off.orbit",
              "enabled": false, "orbitProject": "orbit", "orbitProjectId": 3,
              "platforms": ["mobile"] },
            { "id": "tasks", "driver": "orbit", "name": "Tasks", "icon": "list",
              "url": "https://tasks.orbit", "previewUrl": "https://feat.tasks.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "needsProject": true,
              "platforms": ["desktop", "mobile"] },
            { "id": "phone", "driver": "orbit", "name": "Phone", "url": "https://phone.orbit",
              "orbitProject": "phone", "orbitProjectId": 9, "platforms": ["mobile"] }
        ]));

        assert_eq!(
            mobile_panels(&settings),
            [
                FfiOrbitPanel {
                    id: "tasks".to_owned(),
                    name: "Tasks".to_owned(),
                    icon: Some("list".to_owned()),
                    url: "https://feat.tasks.orbit".to_owned(),
                    preview_active: true,
                    orbit_project: Some("orbit".to_owned()),
                    orbit_project_id: 3,
                    needs_project: true,
                },
                FfiOrbitPanel {
                    id: "phone".to_owned(),
                    name: "Phone".to_owned(),
                    icon: None,
                    url: "https://phone.orbit".to_owned(),
                    preview_active: false,
                    orbit_project: Some("phone".to_owned()),
                    orbit_project_id: 9,
                    needs_project: false,
                },
            ]
        );
        let ffi: crate::FfiOrbitProfileSettings = settings.into();
        assert_eq!(ffi.mobile_panels.len(), 2);
    }

    #[test]
    fn profiles_without_a_readable_panels_section_offer_no_mobile_panels() {
        let mut empty = settings(&json!([]));
        assert!(mobile_panels(&empty).is_empty());
        empty.document.remove("panels");
        assert!(mobile_panels(&empty).is_empty());
        empty.document.insert("panels".to_owned(), json!("broken"));
        assert!(mobile_panels(&empty).is_empty());
    }

    // ─── Panel bridge ─────────────────────────────────────────────────────────────────────────

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use conn_orbit::HubTransport;
    use conn_orbit::hub::{BoxFuture, HubError, HubMethod, HubRequest, HubResponse};
    use conn_orbit::panels::bridge_guard::{CAPABILITY_API_SEND, FORMER_HUB_HOST};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use crate::orbit::OrbitCore;

    /// Synthetic secrets a server, the Hub or a proxy might attach. None may reach a page.
    const HELD_SESSION: &str = "synthetic-held-session-31be70";
    const COOKIE: &str = "synthetic-cookie-77d1aa";
    const BEARER: &str = "synthetic-bearer-0c4f19";

    /// A local server answering every request with `answer` and recording what reached it.
    struct Fixture {
        port: u16,
        hits: Arc<AtomicUsize>,
        heads: Arc<Mutex<Vec<String>>>,
    }

    fn fixture(answer: String) -> Fixture {
        let rt = crate::shared_runtime().expect("runtime");
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let (count, seen) = (Arc::clone(&hits), Arc::clone(&heads));
        rt.spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0_u8; 64 * 1024];
                let read = stream.read(&mut buf).await.unwrap_or(0);
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..read]).to_lowercase());
                let _ = stream.write_all(answer.as_bytes()).await;
                let _ = stream.shutdown().await;
            }
        });
        Fixture { port, hits, heads }
    }

    fn answer(status: &str, headers: &[&str], body: &str) -> String {
        let mut text = format!("HTTP/1.1 {status}\r\n");
        for header in headers {
            text.push_str(header);
            text.push_str("\r\n");
        }
        text.push_str(&format!(
            "content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        ));
        text
    }

    fn bridge_request(url: &str) -> FfiPanelBridgeRequest {
        FfiPanelBridgeRequest {
            registration_id: "tasks".to_owned(),
            profile_id: 7,
            route: "https://tasks.orbit/app".to_owned(),
            committed_origin: "https://tasks.orbit".to_owned(),
            method: "get".to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
            body: None,
            timeout_ms: Some(5_000),
        }
    }

    fn relay(
        bridge: &PanelBridge,
        request: FfiPanelBridgeRequest,
    ) -> Result<FfiPanelBridgeResponse, FfiPanelBridgeError> {
        check_request_bounds(&request)?;
        crate::shared_runtime()
            .expect("runtime")
            .block_on(bridge.relay(request))
    }

    fn not_hub() -> PanelBridge {
        PanelBridge::new(HubIdentity::fixed(&["https://hub.orbit"], &[]))
    }

    fn assert_no_secret(text: &str) {
        for secret in [HELD_SESSION, COOKIE, BEARER] {
            assert!(!text.contains(secret), "{secret} reached the page: {text}");
        }
    }

    #[test]
    fn panel_bridge_returns_only_status_allowlisted_headers_and_body() {
        let server = fixture(answer(
            "200 OK",
            &[
                "content-type: application/json",
                &format!("set-cookie: session={COOKIE}; HttpOnly"),
                &format!("authorization: Bearer {BEARER}"),
                &format!("x-orbit-held-session: {HELD_SESSION}"),
                "www-authenticate: Bearer realm=\"orbit\"",
                "etag: \"v1\"",
            ],
            r#"{"ok":true}"#,
        ));
        let response = relay(
            &not_hub(),
            bridge_request(&format!("http://127.0.0.1:{}/api/items", server.port)),
        )
        .expect("answer");
        assert_eq!(response.status, 200);
        assert_eq!(response.status_text, "OK");
        assert_eq!(response.body, br#"{"ok":true}"#);
        assert!(!response.truncated);
        let names: Vec<&str> = response.headers.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["content-length", "content-type", "etag"]);
        assert_no_secret(&format!("{response:?}"));
        // The request went out as the page wrote it, upper-cased, with no cookie of its own.
        let head = server.heads.lock().unwrap()[0].clone();
        assert!(head.starts_with("get /api/items http/1.1"), "{head}");
        assert!(
            !head.contains("cookie:") && !head.contains("authorization:"),
            "{head}"
        );
    }

    #[test]
    fn panel_bridge_never_follows_a_redirect() {
        let target = fixture(answer("200 OK", &[], "followed"));
        let redirect = fixture(answer(
            "302 Found",
            &[&format!("location: http://127.0.0.1:{}/next", target.port)],
            "",
        ));
        let response = relay(
            &not_hub(),
            bridge_request(&format!("http://127.0.0.1:{}/start", redirect.port)),
        )
        .expect("answer");
        assert_eq!(response.status, 302);
        assert_eq!(
            response
                .headers
                .iter()
                .find(|h| h.name == "location")
                .map(|h| h.value.as_str()),
            Some(format!("http://127.0.0.1:{}/next", target.port).as_str())
        );
        assert_eq!(
            target.hits.load(Ordering::SeqCst),
            0,
            "the redirect was followed"
        );
    }

    #[test]
    fn panel_bridge_refuses_hub_credential_endpoints_before_sending() {
        let server = fixture(answer("200 OK", &[], &format!(r#"{{"token":"{BEARER}"}}"#)));
        let hub = PanelBridge::new(HubIdentity::fixed(
            &["https://hub.orbit"],
            &[std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)],
        ));
        for path in [
            "/api/v1/github/token",
            "/API/v1//github/%74oken/",
            "/api/v1/conn/environments/env-1/session",
            "/api/v1/nodes/whoami/enroll",
        ] {
            for method in ["GET", "POST", "DELETE"] {
                let mut request =
                    bridge_request(&format!("http://127.0.0.1:{}{path}", server.port));
                request.method = method.to_owned();
                let error = relay(&hub, request).expect_err("refused");
                assert!(
                    matches!(error, FfiPanelBridgeError::HubCredentialRefused { .. }),
                    "{method} {path}: {error:?}"
                );
            }
        }
        // A routing header naming the Hub makes a request to another host the Hub's.
        let mut steered = bridge_request(&format!(
            "http://127.0.0.1:{}/api/v1/github/token",
            server.port
        ));
        steered.headers.push(FfiPanelBridgeHeader {
            name: "X-Forwarded-Host".to_owned(),
            value: "hub.orbit".to_owned(),
        });
        assert!(matches!(
            relay(&not_hub(), steered),
            Err(FfiPanelBridgeError::HubCredentialRefused { .. })
        ));
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            0,
            "a refused request was sent"
        );

        // An allowed Hub read goes out without the caller's routing headers.
        let mut allowed = bridge_request(&format!("http://127.0.0.1:{}/api/v1/tasks", server.port));
        allowed.headers = vec![
            FfiPanelBridgeHeader {
                name: "Host".into(),
                value: "hub.orbit".into(),
            },
            FfiPanelBridgeHeader {
                name: "Forwarded".into(),
                value: "host=hub.orbit".into(),
            },
            FfiPanelBridgeHeader {
                name: "Accept".into(),
                value: "application/json".into(),
            },
        ];
        let response = relay(&hub, allowed).expect("answer");
        assert_eq!(response.status, 200);
        let head = server.heads.lock().unwrap()[0].clone();
        assert!(head.contains("accept: application/json"), "{head}");
        assert!(
            !head.contains("hub.orbit") && !head.contains("forwarded"),
            "{head}"
        );
    }

    /// The Hub still answers at its former host. The bridge refuses credential requests there with
    /// no Hub address known, by URL and by routing header.
    #[test]
    fn panel_bridge_refuses_credentials_at_the_former_hub_host_without_dns() {
        let server = fixture(answer("200 OK", &[], &format!(r#"{{"token":"{BEARER}"}}"#)));
        let bridge = not_hub();
        let direct = bridge_request(&format!("https://{FORMER_HUB_HOST}/api/v1/github/token"));
        let mut steered = bridge_request(&format!(
            "http://127.0.0.1:{}/api/v1/github/token",
            server.port
        ));
        steered.headers.push(FfiPanelBridgeHeader {
            name: "Forwarded".to_owned(),
            value: format!("host={FORMER_HUB_HOST}"),
        });
        for request in [direct, steered] {
            let error = relay(&bridge, request).expect_err("refused");
            assert!(
                matches!(error, FfiPanelBridgeError::HubCredentialRefused { .. }),
                "{error:?}"
            );
        }
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn panel_bridge_refuses_another_name_for_a_hub_address() {
        let server = fixture(answer("200 OK", &[], "hub"));
        let hub = PanelBridge::new(HubIdentity::fixed(
            &["https://hub.orbit"],
            &[
                std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
            ],
        ));
        let error = relay(
            &hub,
            bridge_request(&format!("http://localhost:{}/api/v1/tasks", server.port)),
        )
        .expect_err("alias refused");
        assert!(
            matches!(&error, FfiPanelBridgeError::HubAliasRefused { message }
                if message.contains("resolves to the Orbit Hub")),
            "{error:?}"
        );
        assert_eq!(server.hits.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn panel_bridge_rejects_requests_outside_its_bounds() {
        let ok = bridge_request("https://api.test/items");
        assert_eq!(check_request_bounds(&ok), Ok(()));
        let cases: Vec<(&str, Box<dyn Fn(&mut FfiPanelBridgeRequest)>)> = vec![
            ("registration", Box::new(|r| r.registration_id = " ".into())),
            ("method", Box::new(|r| r.method = "GET /".into())),
            ("long method", Box::new(|r| r.method = "A".repeat(17))),
            ("scheme", Box::new(|r| r.url = "file:///etc/hosts".into())),
            ("relative", Box::new(|r| r.url = "/api/items".into())),
            (
                "long url",
                Box::new(|r| {
                    r.url = format!("https://a.test/{}", "a".repeat(MAX_BRIDGE_URL_CHARS))
                }),
            ),
            (
                "headers",
                Box::new(|r| {
                    r.headers = vec![
                        FfiPanelBridgeHeader {
                            name: "a".into(),
                            value: "b".into()
                        };
                        MAX_BRIDGE_HEADERS + 1
                    ];
                }),
            ),
            (
                "header size",
                Box::new(|r| {
                    r.headers = vec![FfiPanelBridgeHeader {
                        name: "a".into(),
                        value: "b".repeat(MAX_BRIDGE_HEADER_BYTES + 1),
                    }];
                }),
            ),
            (
                "body",
                Box::new(|r| r.body = Some(vec![0; MAX_BRIDGE_REQUEST_BODY + 1])),
            ),
            ("timeout", Box::new(|r| r.timeout_ms = Some(0))),
            (
                "long timeout",
                Box::new(|r| r.timeout_ms = Some(MAX_BRIDGE_TIMEOUT_MS + 1)),
            ),
        ];
        for (label, change) in cases {
            let mut request = ok.clone();
            change(&mut request);
            assert!(
                matches!(
                    check_request_bounds(&request),
                    Err(FfiPanelBridgeError::InvalidRequest { .. })
                ),
                "{label}"
            );
        }
        // A response larger than the cap comes back truncated.
        let big = "x".repeat(MAX_BRIDGE_RESPONSE_BODY + 10);
        let server = fixture(answer("200 OK", &["content-type: text/plain"], &big));
        let response = relay(
            &not_hub(),
            bridge_request(&format!("http://127.0.0.1:{}/big", server.port)),
        )
        .expect("answer");
        assert!(response.truncated);
        assert_eq!(response.body.len(), MAX_BRIDGE_RESPONSE_BODY);
    }

    /// The Hub reads the bridge makes: `/me` with profile `bound`, and that profile's panels.
    struct ProfileHub {
        bound: Option<i64>,
        items: Value,
    }

    impl HubTransport for ProfileHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            let body = match (request.method, request.path.as_str()) {
                (HubMethod::Get, "/me") => json!({ "data": {
                    "name": "phone",
                    "profile": self.bound.map(|id| json!({
                        "id": id, "name": "Nick", "settings_version": 1,
                        "updated_at": "2026-12-18T00:00:00Z"
                    })),
                }}),
                (HubMethod::Get, path)
                    if Some(path)
                        == self
                            .bound
                            .map(|id| format!("/profiles/{id}/settings"))
                            .as_deref() =>
                {
                    json!({ "data": {
                        "profile_id": self.bound, "version": 1, "updated_at": "2026-12-18T00:00:00Z",
                        "settings": { "workspaces": [], "panels": { "schema": 2, "items": self.items } }
                    }})
                }
                _ => return Box::pin(async { Err(HubError::Network("unexpected".into())) }),
            };
            Box::pin(async move {
                Ok(HubResponse {
                    status: 200,
                    body: body.to_string(),
                })
            })
        }
    }

    fn core(bound: Option<i64>) -> Arc<OrbitCore> {
        let items = json!([
            { "id": "tasks", "driver": "orbit", "name": "Tasks", "url": "https://tasks.orbit/app",
              "orbitProject": "orbit", "orbitProjectId": 3, "platforms": ["mobile"],
              "capabilities": [CAPABILITY_API_SEND] },
            { "id": "ungranted", "driver": "orbit", "name": "Plain", "url": "https://plain.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "platforms": ["mobile"] },
            { "id": "desk", "driver": "orbit", "name": "Desk", "url": "https://desk.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "capabilities": [CAPABILITY_API_SEND] }
        ]);
        OrbitCore::with_transport(Arc::new(ProfileHub { bound, items })).expect("core")
    }

    fn send(
        core: &OrbitCore,
        request: FfiPanelBridgeRequest,
    ) -> Result<FfiPanelBridgeResponse, FfiPanelBridgeError> {
        crate::shared_runtime()
            .expect("runtime")
            .block_on(core.panel_bridge_send(request))
    }

    #[test]
    fn panel_bridge_binds_registration_profile_route_and_origin() {
        let server = fixture(answer("200 OK", &["content-type: text/plain"], "hello"));
        let url = format!("http://127.0.0.1:{}/hello", server.port);
        let bound = core(Some(7));
        assert_eq!(
            send(&bound, bridge_request(&url)).expect("answer").body,
            b"hello"
        );

        let mut other_profile = bridge_request(&url);
        other_profile.profile_id = 8;
        assert_eq!(
            send(&bound, other_profile),
            Err(FfiPanelBridgeError::ProfileChanged)
        );
        assert_eq!(
            send(&core(None), bridge_request(&url)),
            Err(FfiPanelBridgeError::ProfileChanged)
        );

        for id in ["missing", "desk"] {
            let mut request = bridge_request(&url);
            request.registration_id = id.to_owned();
            assert_eq!(
                send(&bound, request),
                Err(FfiPanelBridgeError::NotRegistered),
                "{id}"
            );
        }
        let mut ungranted = bridge_request(&url);
        ungranted.registration_id = "ungranted".to_owned();
        ungranted.route = "https://plain.orbit".to_owned();
        ungranted.committed_origin = "https://plain.orbit".to_owned();
        assert_eq!(
            send(&bound, ungranted),
            Err(BindingRefusal::NotGranted.into())
        );

        let mut moved = bridge_request(&url);
        moved.route = "https://tasks.orbit/elsewhere".to_owned();
        assert_eq!(
            send(&bound, moved),
            Err(BindingRefusal::RouteChanged.into())
        );
        let mut foreign = bridge_request(&url);
        foreign.committed_origin = "https://evil.test".to_owned();
        assert_eq!(
            send(&bound, foreign),
            Err(BindingRefusal::OriginMismatch.into())
        );

        let mut bad = bridge_request(&url);
        bad.method = String::new();
        assert!(matches!(
            send(&bound, bad),
            Err(FfiPanelBridgeError::InvalidRequest { .. })
        ));
        assert_eq!(
            server.hits.load(Ordering::SeqCst),
            1,
            "only the bound request was sent"
        );
    }

    fn authorize(
        core: &OrbitCore,
        request: FfiPanelHostActionRequest,
    ) -> Result<(), FfiPanelBridgeError> {
        crate::shared_runtime()
            .expect("runtime")
            .block_on(core.panel_bridge_authorize_host_action(request))
    }

    fn open_task_agent(environment_id: &str, thread_id: &str) -> FfiPanelHostActionRequest {
        FfiPanelHostActionRequest {
            registration_id: "tasks".to_owned(),
            profile_id: 7,
            route: "https://tasks.orbit/app".to_owned(),
            committed_origin: "https://tasks.orbit".to_owned(),
            action: FfiPanelHostAction::OpenTaskAgent {
                environment_id: environment_id.to_owned(),
                thread_id: thread_id.to_owned(),
                task_id: Some(624),
                agent_label: Some("Implementer".to_owned()),
            },
        }
    }

    fn with_action(
        environment_id: &str,
        thread_id: &str,
        task_id: Option<i64>,
        agent_label: Option<String>,
    ) -> FfiPanelHostActionRequest {
        let mut request = open_task_agent(environment_id, thread_id);
        request.action = FfiPanelHostAction::OpenTaskAgent {
            environment_id: environment_id.to_owned(),
            thread_id: thread_id.to_owned(),
            task_id,
            agent_label,
        };
        request
    }

    #[test]
    fn panel_bridge_offers_mission_control_on_mobile_and_keeps_desktop_only_panels_off_it() {
        // Mission Control's registration as Orbit syncs it: Desktop and iPhone, bridge granted.
        let settings = settings(&json!([
            { "id": "orbit", "driver": "orbit", "name": "Mission Control", "icon": "orbit",
              "url": "https://mission-control.orbit/app", "orbitProject": "orbit", "orbitProjectId": 3,
              "platforms": ["desktop", "mobile"], "capabilities": [CAPABILITY_API_SEND] },
            { "id": "desk", "driver": "orbit", "name": "Desk", "url": "https://desk.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "platforms": ["desktop"],
              "capabilities": [CAPABILITY_API_SEND] },
            { "id": "legacy", "driver": "orbit", "name": "Legacy", "url": "https://legacy.orbit",
              "orbitProject": "orbit", "orbitProjectId": 3, "capabilities": [CAPABILITY_API_SEND] }
        ]));
        let descriptors = settings
            .profile_panels()
            .expect("readable")
            .expect("section")
            .orbit_descriptors();
        let offered = |platform| -> Vec<String> {
            descriptors
                .iter()
                .filter(|panel| panel.supports_platform(platform))
                .map(|panel| panel.id.clone())
                .collect()
        };
        assert_eq!(offered(OrbitPanelPlatform::Mobile), ["orbit"]);
        assert_eq!(
            offered(OrbitPanelPlatform::Desktop),
            ["orbit", "desk", "legacy"]
        );
        let phone: Vec<String> = mobile_panels(&settings)
            .into_iter()
            .map(|panel| panel.id)
            .collect();
        assert_eq!(phone, ["orbit"]);
        // A desktop-only registration is not registered for the phone's bridge either.
        assert_eq!(
            bind_registration(
                &settings,
                "desk",
                "https://desk.orbit",
                "https://desk.orbit"
            ),
            Err(FfiPanelBridgeError::NotRegistered)
        );
        assert_eq!(
            bind_registration(
                &settings,
                "orbit",
                "https://mission-control.orbit/app",
                "https://mission-control.orbit"
            ),
            Ok(())
        );
    }

    #[test]
    fn panel_bridge_authorizes_open_task_agent_under_the_request_binding() {
        let bound = core(Some(7));
        assert_eq!(
            authorize(&bound, open_task_agent("env-01J.task:7", "thread_9f2c-1")),
            Ok(())
        );
        assert_eq!(
            authorize(&bound, with_action("env-1", "t-1", None, None)),
            Ok(())
        );

        // Another profile, or none, is bound now.
        let mut other_profile = open_task_agent("env-1", "t-1");
        other_profile.profile_id = 8;
        assert_eq!(
            authorize(&bound, other_profile),
            Err(FfiPanelBridgeError::ProfileChanged)
        );
        assert_eq!(
            authorize(&core(None), open_task_agent("env-1", "t-1")),
            Err(FfiPanelBridgeError::ProfileChanged)
        );
        // Unregistered and desktop-only panels.
        for id in ["missing", "desk"] {
            let mut request = open_task_agent("env-1", "t-1");
            request.registration_id = id.to_owned();
            assert_eq!(
                authorize(&bound, request),
                Err(FfiPanelBridgeError::NotRegistered),
                "{id}"
            );
        }
        // A registration without the bridge grant gets no host action.
        let mut ungranted = open_task_agent("env-1", "t-1");
        ungranted.registration_id = "ungranted".to_owned();
        ungranted.route = "https://plain.orbit".to_owned();
        ungranted.committed_origin = "https://plain.orbit".to_owned();
        assert_eq!(
            authorize(&bound, ungranted),
            Err(BindingRefusal::NotGranted.into())
        );
        // A moved route or a foreign origin.
        let mut moved = open_task_agent("env-1", "t-1");
        moved.route = "https://tasks.orbit/elsewhere".to_owned();
        assert_eq!(
            authorize(&bound, moved),
            Err(BindingRefusal::RouteChanged.into())
        );
        let mut foreign = open_task_agent("env-1", "t-1");
        foreign.committed_origin = "https://evil.test".to_owned();
        assert_eq!(
            authorize(&bound, foreign),
            Err(BindingRefusal::OriginMismatch.into())
        );
    }

    #[test]
    fn panel_bridge_refuses_host_actions_with_invalid_ids() {
        assert_eq!(check_host_action(&open_task_agent("env-1", "t-1")), Ok(()));
        let long = "a".repeat(MAX_HOST_ACTION_ID_BYTES + 1);
        let mut blank_registration = open_task_agent("env-1", "t-1");
        blank_registration.registration_id = " ".to_owned();
        let refused: Vec<(&str, FfiPanelHostActionRequest)> = vec![
            ("empty environment", open_task_agent("", "t-1")),
            ("empty thread", open_task_agent("env-1", "")),
            ("blank", open_task_agent(" ", "t-1")),
            ("padded", open_task_agent(" env-1", "t-1")),
            ("path", open_task_agent("env-1", "../t-1")),
            ("slash", open_task_agent("env/1", "t-1")),
            ("url", open_task_agent("env-1", "https://evil.test")),
            ("query", open_task_agent("env-1", "t-1?token=x")),
            ("long", open_task_agent(&long, "t-1")),
            ("unicode", open_task_agent("env-1", "t\u{2011}1")),
            ("registration", blank_registration),
            ("task", with_action("env-1", "t-1", Some(0), None)),
            (
                "blank label",
                with_action("env-1", "t-1", None, Some(" ".to_owned())),
            ),
            (
                "long label",
                with_action(
                    "env-1",
                    "t-1",
                    None,
                    Some("x".repeat(MAX_HOST_ACTION_LABEL_CHARS + 1)),
                ),
            ),
        ];
        let bound = core(Some(7));
        for (label, request) in refused {
            assert!(
                matches!(
                    check_host_action(&request),
                    Err(FfiPanelBridgeError::InvalidRequest { .. })
                ),
                "{label}"
            );
            // The FFI entry refuses it before it reads the profile.
            assert!(
                matches!(
                    authorize(&bound, request),
                    Err(FfiPanelBridgeError::InvalidRequest { .. })
                ),
                "{label}"
            );
        }
    }

    #[test]
    fn panel_bridge_errors_carry_no_transport_detail() {
        // Nothing listens on port 9 of a reserved test address: an unreachable host.
        let error = relay(&not_hub(), {
            let mut request = bridge_request("http://127.0.0.1:9/");
            request.timeout_ms = Some(2_000);
            request
        })
        .expect_err("unreachable");
        assert!(
            matches!(
                error,
                FfiPanelBridgeError::Unreachable | FfiPanelBridgeError::Timeout
            ),
            "{error:?}"
        );
        assert!(!error.to_string().contains("127.0.0.1"), "{error}");
    }
}
