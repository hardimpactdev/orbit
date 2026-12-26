//! Publishes ConnMacApp's active offscreen CEF surfaces to Annotator (`~/.annotator/surfaces/<pid>.json`)
//! and serves authenticated `POST /hit-test` requests over loopback so Annotator can highlight
//! and annotate individual DOM elements inside CEF surfaces while keeping ConnMacApp's desktop
//! window context.
//!
//! Contract: `annotator/apps/mac/docs/surfaces.md`.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::net::{Ipv4Addr, TcpListener as StdTcpListener};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use conn_web::CdpHandle;
use gpui_kit::{App, Bounds, Pixels, Window};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};

use crate::screen_anchor::{ScreenRect, window_screen_geometry};

/// Minimum surface dimension accepted by Annotator's manifest contract (`2 × 2` pt).
const MIN_SURFACE_SIZE_PT: f64 = 2.0;
/// Maximum serialized manifest size allowed by `surfaces.md` (256 KiB).
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Maximum HTTP hit-test response body allowed by `surfaces.md` (64 KiB).
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
/// Cap on HTTP request head bytes for `POST /hit-test`.
const MAX_HEAD_BYTES: usize = 16 * 1024;
/// Cap on HTTP request body bytes for `POST /hit-test`.
const MAX_BODY_BYTES: usize = 16 * 1024;
/// Socket read timeout for local loopback requests.
const READ_TIMEOUT: Duration = Duration::from_millis(250);
/// Hard budget for in-process CDP DOM hit-testing (safely inside Annotator's 150 ms deadline).
const HIT_TEST_TIMEOUT: Duration = Duration::from_millis(120);

/// Rectangle in logical points (`CoreGraphics` top-left screen points for manifests, or
/// surface-local CSS points when paired with `"frameCoordinateSpace": "surface"`).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SurfaceFrame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl SurfaceFrame {
    #[must_use]
    fn is_finite_and_at_least(&self, min_size: f64) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width >= min_size
            && self.height >= min_size
    }

    #[must_use]
    pub fn rounded(&self) -> Self {
        Self {
            x: round_coord(self.x),
            y: round_coord(self.y),
            width: round_coord(self.width),
            height: round_coord(self.height),
        }
    }
}

fn round_coord(value: f64) -> f64 {
    let rounded = value.round();
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Converts a GPUI window-local rect `(x, y, width, height)` (top-left origin, points) into
/// global macOS CoreGraphics / Accessibility top-left screen coordinates, clipped to the window's
/// content view. Returns `None` when coordinates are non-finite or the clipped rect is smaller
/// than `2 × 2` pt.
#[must_use]
pub(crate) fn local_rect_to_global_top_left(
    content_view: ScreenRect,
    primary_screen_height: f64,
    local: (f32, f32, f32, f32),
) -> Option<SurfaceFrame> {
    let (lx, ly, lw, lh) = (
        f64::from(local.0),
        f64::from(local.1),
        f64::from(local.2),
        f64::from(local.3),
    );
    let finite = [
        content_view.x,
        content_view.y,
        content_view.width,
        content_view.height,
        primary_screen_height,
        lx,
        ly,
        lw,
        lh,
    ]
    .iter()
    .all(|v| v.is_finite());
    if !finite
        || content_view.width <= 0.0
        || content_view.height <= 0.0
        || primary_screen_height <= 0.0
    {
        return None;
    }

    let left = lx.max(0.0);
    let top = ly.max(0.0);
    let right = (lx + lw).min(content_view.width);
    let bottom = (ly + lh).min(content_view.height);
    let width = right - left;
    let height = bottom - top;
    if width < MIN_SURFACE_SIZE_PT || height < MIN_SURFACE_SIZE_PT {
        return None;
    }

    // `content_view` is in AppKit global screen coordinates (origin bottom-left of primary
    // display, `y` up). Its top edge in AppKit is `content_view.y + content_view.height`, which
    // flips to CoreGraphics top-left `y` via `primary_screen_height - top_appkit`.
    let view_top_cg = primary_screen_height - (content_view.y + content_view.height);
    let frame = SurfaceFrame {
        x: content_view.x + left,
        y: view_top_cg + top,
        width,
        height,
    };
    frame
        .is_finite_and_at_least(MIN_SURFACE_SIZE_PT)
        .then_some(frame)
}

/// Computes the global top-left screen frame and optional `CGWindowID` for a GPUI window-local
/// `Bounds<Pixels>`.
#[must_use]
pub fn window_surface_frame(
    window: &Window,
    bounds: Bounds<Pixels>,
) -> Option<(Option<u32>, SurfaceFrame)> {
    let geometry = window_screen_geometry(window)?;
    let frame = local_rect_to_global_top_left(
        geometry.content_view,
        geometry.primary_screen_height,
        (
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        ),
    )?;
    Some((geometry.window_id, frame))
}

/// Decode strictly so malformed names fail closed and a shortened path ends on a
/// complete UTF-8 character. Keep the original encoding on the wire.
fn decode_percent(raw: &str) -> Option<String> {
    let mut bytes = raw.bytes();
    let mut decoded = Vec::with_capacity(raw.len());
    while let Some(byte) = bytes.next() {
        decoded.push(if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        });
    }
    String::from_utf8(decoded).ok()
}

fn sensitive_parameter(item: &str) -> bool {
    let raw = item.split_once('=').map_or(item, |(key, _)| key);
    let Some(decoded) = decode_percent(raw) else {
        return true;
    };
    let name = decoded
        .trim_matches(|c: char| c.is_whitespace() || c == '+')
        .to_ascii_lowercase();
    let key = name.replace(['-', '_'], "");
    matches!(
        key.as_str(),
        "auth"
            | "authorization"
            | "key"
            | "password"
            | "passwd"
            | "pwd"
            | "bearer"
            | "session"
            | "sessionid"
            | "sid"
            | "code"
            | "sig"
            | "jwt"
            | "nonce"
            | "state"
    ) || crate::web_panel::BRIDGE_URL_PARAMS.contains(&name.as_str())
        || name.starts_with("x-amz-")
        || name.starts_with("x-goog-")
        || [
            "token",
            "secret",
            "signature",
            "credential",
            "credentials",
            "apikey",
            "accesskey",
            "privatekey",
        ]
        .iter()
        .any(|suffix| key.ends_with(suffix))
        || ["_key", "-key", "_password", "-password"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
}

/// Annotator's URLSanitizer plus Conn bridge and signed storage URL parameters.
fn sanitize_url(raw: &str) -> Option<String> {
    const LIMIT: usize = 1000;
    let mut url = url::Url::parse(raw.trim()).ok()?;
    if url.host_str().is_none_or(str::is_empty)
        && url.scheme() != "file"
        && !(url.scheme() == "about" && url.path() == "blank")
    {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
    }
    url.set_fragment(None);
    if let Some(query) = url.query() {
        let kept = query
            .split('&')
            .filter(|item| !sensitive_parameter(item))
            .collect::<Vec<_>>()
            .join("&");
        url.set_query((!kept.is_empty()).then_some(&kept));
    }
    if url.as_str().len() <= LIMIT {
        return Some(url.into());
    }
    url.set_query(None);
    let path_start = url.as_str().len() - url.path().len();
    let mut route = String::from(url);
    if route.len() > LIMIT {
        if path_start > LIMIT {
            return None;
        }
        route.truncate(route.floor_char_boundary(LIMIT));
        while decode_percent(&route[path_start..]).is_none() {
            route.pop()?;
        }
    }
    Some(route)
}

/// Web geometry stays in the outer CSS viewport, independent of the desktop frame.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebAnchor {
    version: u8,
    pathname: String,
    selector: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    frame_path: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    shadow_path: Vec<String>,
    bounding_box: SurfaceFrame,
    x: f64,
    y: f64,
    fx: f64,
    fy: f64,
    scroll_x: f64,
    scroll_y: f64,
    viewport_width: f64,
    viewport_height: f64,
    is_fixed: bool,
    tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    modal: Option<bool>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    conn_anchor: Option<ConnAnchor>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct ConnAnchor {
    v: u8,
    selector: String,
    fx: f64,
    fy: f64,
}

impl WebAnchor {
    fn validated(mut self, route: &str) -> Option<Self> {
        let path = url::Url::parse(route).ok()?;
        if self.version != 1
            || !self.pathname.starts_with('/')
            || self.pathname != path.path()
            || !self.bounding_box.is_finite_and_at_least(f64::MIN_POSITIVE)
            || !(0.0..=100.0).contains(&self.x)
            || !(0.0..=1.0).contains(&self.fx)
            || !(0.0..=1.0).contains(&self.fy)
            || self.viewport_width <= 0.0
            || self.viewport_height <= 0.0
            || ![
                self.y,
                self.scroll_x,
                self.scroll_y,
                self.viewport_width,
                self.viewport_height,
            ]
            .into_iter()
            .all(f64::is_finite)
        {
            return None;
        }
        let parts = self
            .shadow_path
            .iter()
            .chain(std::iter::once(&self.selector));
        let mut positional = false;
        for part in self.frame_path.iter().chain(parts.clone()) {
            if part.trim().is_empty() {
                return None;
            }
            positional |= part.contains(":nth-of-type(") || part.contains(":nth-child(");
        }
        if positional {
            self.text.as_ref()?;
        } else {
            self.text = None;
        }
        // Never accept a second, unchecked selector supplied by the page.
        if self.frame_path.is_empty() {
            self.conn_anchor = Some(ConnAnchor {
                v: 1,
                selector: parts.map(String::as_str).collect::<Vec<_>>().join(" >>> "),
                fx: self.fx,
                fy: self.fy,
            });
        }
        Some(self)
    }
}

// A malformed optional extension must not invalidate an otherwise useful DOM hit.
fn optional_anchor<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<WebAnchor>, D::Error> {
    Ok(serde_json::from_value(Value::deserialize(input)?).ok())
}

/// DOM element hit-test response matching Annotator's `surfaces.md` schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HitTestResult {
    pub tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classes: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub a11y_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_anchor",
        skip_serializing_if = "Option::is_none"
    )]
    pub web_anchor: Option<WebAnchor>,
    pub frame_coordinate_space: String,
    pub frame: SurfaceFrame,
}

/// Check string values, not JSON keys or geometry. For example, a short OAuth
/// code must not match the version, and a bridge URL may be the page's origin.
fn reflects_credentials(raw: &str, hit: &HitTestResult) -> bool {
    let Ok(url) = url::Url::parse(raw.trim()) else {
        return false;
    };
    let params = url
        .query()
        .into_iter()
        .flat_map(|q| q.split('&'))
        .filter(|item| sensitive_parameter(item))
        .filter_map(|item| item.split_once('=').map(|(_, value)| value));
    let credentials = [url.username(), url.password().unwrap_or_default()]
        .into_iter()
        .chain(params)
        .filter(|s| !s.is_empty());
    let mut fields = [
        hit.selector.as_deref(),
        hit.element_path.as_deref(),
        hit.id.as_deref(),
        hit.text.as_deref(),
        hit.a11y_id.as_deref(),
        hit.component.as_deref(),
        hit.file.as_deref(),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>();
    fields.extend(hit.classes.iter().flatten().map(String::as_str));
    if let Some(anchor) = &hit.web_anchor {
        fields.extend([anchor.pathname.as_str(), &anchor.selector, &anchor.tag]);
        fields.extend(anchor.text.as_deref());
        fields.extend(
            anchor
                .frame_path
                .iter()
                .chain(&anchor.shadow_path)
                .map(String::as_str),
        );
    }
    for raw in credentials {
        let decoded = decode_percent(raw);
        let form = raw
            .contains('+')
            .then(|| decode_percent(&raw.replace('+', " ")))
            .flatten();
        for secret in [Some(raw), decoded.as_deref(), form.as_deref()]
            .into_iter()
            .flatten()
        {
            if fields.iter().any(|field| field.contains(secret)) {
                return true;
            }
        }
    }
    false
}

impl HitTestResult {
    fn normalized(mut self) -> Option<Self> {
        let tag = self.tag.trim().to_ascii_lowercase();
        if tag.is_empty() || !self.frame.is_finite_and_at_least(0.5) {
            return None;
        }
        self.tag = tag;
        let raw = self.url.take();
        self.url = raw.as_deref().and_then(sanitize_url);
        self.web_anchor = self
            .web_anchor
            .and_then(|anchor| anchor.validated(self.url.as_deref()?));
        if raw
            .as_deref()
            .is_some_and(|url| reflects_credentials(url, &self))
        {
            return None;
        }
        if self.frame_coordinate_space.trim().is_empty() {
            self.frame_coordinate_space = "surface".to_owned();
        }
        Some(self)
    }
}

/// Asynchronous future returned by [`SurfaceHitTester::hit_test`].
pub type HitTestFuture = Pin<Box<dyn Future<Output = Option<HitTestResult>> + Send>>;

/// Backend queried by `POST /hit-test` for a registered offscreen surface.
pub trait SurfaceHitTester: fmt::Debug + Send + Sync {
    fn hit_test(&self, local_x: f64, local_y: f64) -> HitTestFuture;
}

/// CDP-backed [`SurfaceHitTester`] for a [`conn_web::BrowserView`].
#[derive(Clone, Debug)]
struct CdpHitTester {
    cdp: CdpHandle,
}

// The DOM API distinguishes a closed shadow host from an ordinary element. JS alone
// sees the host for both. Release the remote reference even on timeout or navigation.
struct HitObjects(CdpHandle, String);

impl Drop for HitObjects {
    fn drop(&mut self) {
        self.0.send(
            "Runtime.releaseObjectGroup",
            serde_json::json!({ "objectGroup": self.1 }),
            Box::new(|_| {}),
        );
    }
}

impl HitObjects {
    async fn request(&self, method: &str, params: Value) -> Option<Value> {
        let (tx, rx) = oneshot::channel();
        self.0.send(
            method,
            params,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        rx.await.ok()?.ok()
    }
}

fn cdp_hit(value: Value, node: Option<&Value>) -> Option<HitTestResult> {
    // Frame URLs are transient inputs to redaction. Never put them on the wire.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct RenderedHit {
        #[serde(flatten)]
        hit: HitTestResult,
        #[serde(default)]
        frame_urls: Vec<String>,
    }
    let RenderedHit {
        mut hit,
        frame_urls,
    } = serde_json::from_value(value).ok()?;
    let open = node.is_some_and(|node| {
        node.get("shadowRoots")
            .and_then(Value::as_array)
            .is_none_or(|roots| roots.iter().all(|root| root["shadowRootType"] != "closed"))
    });
    if !open {
        hit.web_anchor = None;
    }
    if frame_urls.iter().any(|url| reflects_credentials(url, &hit)) {
        return None;
    }
    Some(hit)
}

const HIT_TEST_JS: &str = include_str!("annotator_hit_test.js");

impl SurfaceHitTester for CdpHitTester {
    fn hit_test(&self, local_x: f64, local_y: f64) -> HitTestFuture {
        let cdp = self.cdp.clone();
        Box::pin(async move {
            if !local_x.is_finite() || !local_y.is_finite() {
                return None;
            }
            let objects = HitObjects(cdp, format!("annotator-{}", uuid::Uuid::new_v4()));
            let target = objects
                .request(
                    "Runtime.evaluate",
                    serde_json::json!({
                        "expression": format!("({HIT_TEST_JS})({local_x}, {local_y})"),
                        "objectGroup": objects.1,
                        "silent": true,
                    }),
                )
                .await?;
            let id = target.pointer("/result/objectId")?.as_str()?;
            let (node, reply) = futures::join!(
                objects.request(
                    "DOM.describeNode",
                    serde_json::json!({"objectId": id, "depth": 0})
                ),
                objects.request(
                    "Runtime.callFunctionOn",
                    serde_json::json!({
                        "objectId": id, "functionDeclaration": HIT_TEST_JS,
                        "arguments": [{"value":local_x}, {"value":local_y}, {"value":true}],
                        "returnByValue": true, "silent": true,
                    })
                ),
            );
            let value = reply?.pointer_mut("/result/value")?.take();
            cdp_hit(value, node.as_ref().and_then(|n| n.get("node")))
        })
    }
}

/// Wraps a [`CdpHandle`] into a shared [`SurfaceHitTester`].
#[must_use]
pub fn cdp_hit_tester(cdp: CdpHandle) -> Arc<dyn SurfaceHitTester> {
    Arc::new(CdpHitTester { cdp })
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "surfaceKind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
enum Owner {
    Browser {
        #[serde(skip_serializing_if = "Option::is_none")]
        environment_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread_id: Option<String>,
    },
    WebPanel {
        panel_id: String,
        is_preview_route: bool,
    },
}

fn owner_id(value: &str) -> Option<String> {
    let id = value.trim();
    ((1..=200).contains(&id.len())
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c)))
    .then(|| id.to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Context {
    #[serde(flatten)]
    owner: Owner,
    document_generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    document_url: Option<String>,
    // Even a URL change that sanitizes to the same route invalidates a frozen click.
    #[serde(skip)]
    revision: u64,
}

/// CEF callbacks invalidate hits immediately. GPUI publishes the next snapshot on prepaint.
#[derive(Clone)]
pub(crate) struct SurfaceState {
    context: Arc<Mutex<Context>>,
    // Never serialized. A panel can reflect its own bridge token in DOM text or a selector.
    bridge_token: Option<Arc<str>>,
}

impl fmt::Debug for SurfaceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SurfaceState").finish_non_exhaustive()
    }
}

impl SurfaceState {
    fn new(owner: Owner, bridge_token: Option<&str>) -> Self {
        Self {
            context: Arc::new(Mutex::new(Context {
                owner,
                document_generation: 0,
                document_url: None,
                revision: 0,
            })),
            bridge_token: bridge_token
                .filter(|token| !token.is_empty())
                .map(Arc::from),
        }
    }

    pub(crate) fn browser() -> Self {
        Self::new(
            Owner::Browser {
                environment_id: None,
                thread_id: None,
            },
            None,
        )
    }

    pub(crate) fn web_panel(
        panel_id: String,
        is_preview_route: bool,
        bridge_token: Option<&str>,
    ) -> Self {
        Self::new(
            Owner::WebPanel {
                panel_id,
                is_preview_route,
            },
            bridge_token,
        )
    }

    fn safe_to_publish(&self, value: &str) -> bool {
        self.bridge_token
            .as_deref()
            .is_none_or(|token| !value.contains(token))
    }

    pub(crate) fn set_browser_owner(
        &self,
        environment: Option<&str>,
        thread: Option<&str>,
    ) -> bool {
        let owner = Owner::Browser {
            environment_id: environment.and_then(owner_id),
            thread_id: thread.and_then(owner_id),
        };
        let Ok(mut current) = self.context.lock() else {
            return false;
        };
        if current.owner == owner {
            return false;
        }
        current.owner = owner;
        current.revision += 1;
        true
    }

    pub(crate) fn invalidate(&self) {
        if let Ok(mut current) = self.context.lock() {
            current.revision += 1;
        }
    }

    pub(crate) fn address_changed(&self, url: &str) {
        let Ok(mut current) = self.context.lock() else {
            return;
        };
        current.document_url = sanitize_url(url).filter(|route| self.safe_to_publish(route));
        current.revision += 1;
    }

    pub(crate) fn load_started(&self, url: &str) {
        let Ok(mut current) = self.context.lock() else {
            return;
        };
        current.document_generation += 1;
        current.document_url = sanitize_url(url).filter(|route| self.safe_to_publish(route));
        current.revision += 1;
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SurfaceMetadata {
    session_id: &'static str,
    generation: u64,
    z_index: u64,
    #[serde(flatten)]
    context: Context,
}

#[derive(Serialize)]
struct HitResponse {
    #[serde(flatten)]
    hit: HitTestResult,
    #[serde(flatten)]
    metadata: SurfaceMetadata,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct SurfaceManifest {
    pid: u32,
    surfaces: Vec<ManifestSurface>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ManifestSurface {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_id: Option<u32>,
    frame: SurfaceFrame,
    hit_test_url: String,
    token: String,
    #[serde(flatten)]
    metadata: SurfaceMetadata,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HitTestRequest {
    surface_id: String,
    local_x: f64,
    local_y: f64,
    #[serde(default)]
    #[expect(dead_code, reason = "part of Annotator surfaces.md request schema")]
    screen_x: Option<f64>,
    #[serde(default)]
    #[expect(dead_code, reason = "part of Annotator surfaces.md request schema")]
    screen_y: Option<f64>,
    #[serde(default)]
    #[expect(dead_code, reason = "part of Annotator surfaces.md request schema")]
    x: Option<f64>,
    #[serde(default)]
    #[expect(dead_code, reason = "part of Annotator surfaces.md request schema")]
    y: Option<f64>,
}

struct RegisteredSurface {
    id: String,
    label: Option<String>,
    window_id: Option<u32>,
    frame: SurfaceFrame,
    hit_tester: Arc<dyn SurfaceHitTester>,
    state: SurfaceState,
    metadata: SurfaceMetadata,
}

struct HitTestServer {
    port: u16,
    token: String,
    shutdown: Option<watch::Sender<bool>>,
}

impl HitTestServer {
    fn start(
        registry: Arc<Mutex<SurfaceRegistryInner>>,
        read_timeout: Duration,
    ) -> io::Result<Self> {
        let token = random_token_hex()?;
        let std_listener = StdTcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = std_listener.local_addr()?.port();
        std_listener.set_nonblocking(true)?;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let listener = {
            let _guard = conn_ui::RT.enter();
            TcpListener::from_std(std_listener)?
        };
        let shared_token: Arc<str> = Arc::from(token.as_str());

        conn_ui::RT.spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let expected = Arc::clone(&shared_token);
                                let registry = Arc::clone(&registry);
                                tokio::spawn(handle_connection(
                                    stream,
                                    expected,
                                    registry,
                                    read_timeout,
                                ));
                            }
                            Err(_) => {
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            port,
            token,
            shutdown: Some(shutdown_tx),
        })
    }

    fn hit_test_url(&self) -> String {
        format!("http://127.0.0.1:{}/hit-test", self.port)
    }
}

impl Drop for HitTestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(true);
        }
    }
}

struct SurfaceRegistryInner {
    manifest_dir: PathBuf,
    pid: u32,
    surfaces: HashMap<String, RegisteredSurface>,
    server: Option<HitTestServer>,
    /// Per-read socket deadline for the hit-test server; production uses [`READ_TIMEOUT`].
    read_timeout: Duration,
    last_manifest: Option<SurfaceManifest>,
    tmp_seq: u64,
    generation: u64,
}

impl SurfaceRegistryInner {
    fn manifest_path(&self) -> PathBuf {
        manifest_path(&self.manifest_dir, self.pid)
    }

    fn build_manifest(&self) -> Option<SurfaceManifest> {
        let server = self.server.as_ref()?;
        if self.surfaces.is_empty() {
            return None;
        }
        let hit_test_url = server.hit_test_url();
        let token = server.token.clone();
        let mut surfaces: Vec<ManifestSurface> = self
            .surfaces
            .values()
            .map(|entry| ManifestSurface {
                id: entry.id.clone(),
                label: entry.label.clone(),
                window_id: entry.window_id,
                frame: entry.frame,
                hit_test_url: hit_test_url.clone(),
                token: token.clone(),
                metadata: entry.metadata.clone(),
            })
            .collect();
        surfaces.sort_by_key(|s| (s.window_id, s.metadata.z_index, s.metadata.generation));
        Some(SurfaceManifest {
            pid: self.pid,
            surfaces,
        })
    }

    fn sync_manifest_to_disk(&mut self) {
        let next = self.build_manifest();
        if self.last_manifest == next {
            return;
        }
        match next {
            Some(manifest) => {
                self.tmp_seq = self.tmp_seq.wrapping_add(1);
                match write_manifest_atomic(&self.manifest_dir, self.pid, self.tmp_seq, &manifest) {
                    Ok(()) => {
                        self.last_manifest = Some(manifest);
                    }
                    Err(err) => {
                        log::warn!("annotator surfaces: failed to write manifest: {err}");
                    }
                }
            }
            None => {
                remove_manifest_file(&self.manifest_path());
                self.last_manifest = None;
            }
        }
    }
}

/// Process-wide (or test-scoped) registry of active offscreen CEF surfaces advertised to Annotator.
pub struct SurfaceRegistry {
    inner: Arc<Mutex<SurfaceRegistryInner>>,
}

impl fmt::Debug for SurfaceRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.inner.lock().map_or(0, |guard| guard.surfaces.len());
        f.debug_struct("SurfaceRegistry")
            .field("surface_count", &count)
            .finish_non_exhaustive()
    }
}

impl SurfaceRegistry {
    /// Creates a registry storing its manifest at `<manifest_dir>/<pid>.json`.
    #[must_use]
    pub fn new(manifest_dir: PathBuf, pid: u32) -> Self {
        Self::with_read_timeout_inner(manifest_dir, pid, READ_TIMEOUT)
    }

    /// Creates a registry whose hit-test server allows `read_timeout` per socket read, so
    /// tests under heavy parallel load are not cut off by the 250 ms production deadline.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_read_timeout(
        manifest_dir: PathBuf,
        pid: u32,
        read_timeout: Duration,
    ) -> Self {
        Self::with_read_timeout_inner(manifest_dir, pid, read_timeout)
    }

    fn with_read_timeout_inner(manifest_dir: PathBuf, pid: u32, read_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SurfaceRegistryInner {
                manifest_dir,
                pid,
                surfaces: HashMap::new(),
                server: None,
                read_timeout,
                last_manifest: None,
                tmp_seq: 0,
                generation: 0,
            })),
        }
    }

    /// Registers or updates an active offscreen CEF surface.
    ///
    /// Deduplicates identical rounded frames and metadata so 120 Hz paint callbacks with
    /// unchanged rects perform zero allocations and zero disk I/O.
    fn upsert(
        &self,
        id: &str,
        label: Option<&str>,
        (window_id, frame): (Option<u32>, SurfaceFrame),
        state: &SurfaceState,
        z_index: u64,
        hit_tester: &Arc<dyn SurfaceHitTester>,
    ) {
        if id.is_empty() || !frame.is_finite_and_at_least(MIN_SURFACE_SIZE_PT) {
            self.remove(id);
            return;
        }
        let rounded = frame.rounded();
        if !rounded.is_finite_and_at_least(MIN_SURFACE_SIZE_PT) {
            self.remove(id);
            return;
        }

        let Ok(mut guard) = self.inner.lock() else {
            return;
        };

        let Ok(context) = state.context.lock() else {
            return;
        };
        // Fast path: unchanged surface on steady-state repaint -> zero allocations, zero disk I/O.
        if let Some(existing) = guard.surfaces.get(id)
            && existing.label.as_deref() == label
            && existing.window_id == window_id
            && existing.frame == rounded
            && existing.metadata.z_index == z_index
            && existing.metadata.context == *context
            && Arc::ptr_eq(&existing.state.context, &state.context)
            && Arc::ptr_eq(&existing.hit_tester, hit_tester)
        {
            return;
        }

        if guard.server.is_none() {
            match HitTestServer::start(Arc::clone(&self.inner), guard.read_timeout) {
                Ok(server) => guard.server = Some(server),
                Err(err) => {
                    log::warn!("annotator surfaces: could not start hit-test server: {err}");
                    return;
                }
            }
        }

        // A process-wide sequence also prevents reuse when a hidden tab reappears.
        static SESSION: OnceLock<String> = OnceLock::new();
        guard.generation += 1;
        let metadata = SurfaceMetadata {
            session_id: SESSION.get_or_init(|| uuid::Uuid::new_v4().to_string()),
            generation: guard.generation,
            z_index,
            context: context.clone(),
        };
        drop(context);
        guard.surfaces.insert(
            id.to_owned(),
            RegisteredSurface {
                id: id.to_owned(),
                label: label.map(str::to_owned),
                window_id,
                frame: rounded,
                hit_tester: Arc::clone(hit_tester),
                state: state.clone(),
                metadata,
            },
        );
        guard.sync_manifest_to_disk();
    }

    /// Unregisters a surface by `id`, removing the manifest file when none remain.
    pub fn remove(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if guard.surfaces.remove(id).is_none() {
            return;
        }
        guard.sync_manifest_to_disk();
    }

    /// Clears all surfaces, stops the loopback HTTP server, and deletes the manifest file.
    pub fn shutdown(&self) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        guard.surfaces.clear();
        guard.server = None;
        guard.last_manifest = None;
        remove_manifest_file(&guard.manifest_path());
    }

    #[cfg(test)]
    fn manifest_path(&self) -> PathBuf {
        self.inner
            .lock()
            .map_or_else(|_| PathBuf::new(), |g| g.manifest_path())
    }

    #[cfg(test)]
    fn server_endpoint(&self) -> Option<(String, String)> {
        let guard = self.inner.lock().ok()?;
        let server = guard.server.as_ref()?;
        Some((server.hit_test_url(), server.token.clone()))
    }
}

impl Drop for SurfaceRegistry {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn default_manifest_dir() -> PathBuf {
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join(".annotator").join("surfaces")
}

fn manifest_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("{pid}.json"))
}

fn remove_manifest_file(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        log::warn!(
            "annotator surfaces: failed to remove manifest {}: {err}",
            path.display()
        );
    }
}

fn global_registry() -> &'static SurfaceRegistry {
    static REGISTRY: OnceLock<SurfaceRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| SurfaceRegistry::new(default_manifest_dir(), std::process::id()))
}

/// Number visible canvases in GPUI prepaint (hitbox) order. Deferred effects
/// run after the draw, so an unchanged stack keeps the same indices next frame.
fn next_z_index(cx: &mut App) -> u64 {
    thread_local! { static NEXT: Cell<u64> = const { Cell::new(0) }; }
    let index = NEXT.get();
    if index == 0 {
        cx.defer(|_| NEXT.set(0));
    }
    NEXT.set(index + 1);
    index
}

pub(crate) fn register(
    id: &str,
    label: &str,
    state: &SurfaceState,
    hit_tester: &Arc<dyn SurfaceHitTester>,
    window: &Window,
    bounds: Bounds<Pixels>,
    cx: &mut App,
) {
    if let Some(geometry) = window_surface_frame(window, bounds) {
        global_registry().upsert(
            id,
            Some(label),
            geometry,
            state,
            next_z_index(cx),
            hit_tester,
        );
    } else {
        remove(id);
    }
}

/// Unregisters a surface from the process-wide Annotator registry.
pub fn remove(id: &str) {
    global_registry().remove(id);
}

/// Removes the process manifest file and stops the loopback hit-test server on clean shutdown.
pub fn shutdown() {
    global_registry().shutdown();
}

fn write_manifest_atomic(
    dir: &Path,
    pid: u32,
    tmp_seq: u64,
    manifest: &SurfaceManifest,
) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_vec_pretty(manifest)
        .map_err(|err| io::Error::other(format!("serialize surface manifest: {err}")))?;
    if json.len() > MAX_MANIFEST_BYTES {
        return Err(io::Error::other(
            "surface manifest exceeds 256 KiB Annotator limit",
        ));
    }
    let target = manifest_path(dir, pid);
    let tmp = dir.join(format!(".{pid}.json.tmp.{tmp_seq}"));
    let result = (|| -> io::Result<()> {
        let mut file = create_private_file(&tmp)?;
        file.write_all(&json)?;
        file.flush()?;
        set_private_permissions(&tmp)?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn create_private_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private_file(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

#[cfg(unix)]
fn set_private_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_permissions(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// 32 random bytes from the OS CSPRNG (`/dev/urandom`), formatted as 64 lowercase hex chars.
fn random_token_hex() -> io::Result<String> {
    let mut bytes = [0_u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn build_http_response(
    status_code: u16,
    reason: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> Vec<u8> {
    let ct_line = match content_type {
        Some(ct) => format!("Content-Type: {ct}\r\n"),
        None => String::new(),
    };
    let head = format!(
        "HTTP/1.1 {status_code} {reason}\r\n\
         {ct_line}\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let mut out = Vec::with_capacity(head.len() + body.len());
    out.extend_from_slice(head.as_bytes());
    out.extend_from_slice(body);
    out
}

fn json_error_body(message: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "error": message }))
        .unwrap_or_else(|_| b"{\"error\":\"internal error\"}".to_vec())
}

struct ParsedHead {
    method: String,
    path: String,
    authorization: Option<String>,
    content_length: usize,
    body_prefix: Vec<u8>,
}

async fn read_request_head(stream: &mut TcpStream, read_timeout: Duration) -> Option<ParsedHead> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 1024];
    let split_pos = loop {
        let read = tokio::time::timeout(read_timeout, stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD_BYTES {
            return None;
        }
    };

    let head_str = std::str::from_utf8(&buf[..split_pos]).ok()?;
    let mut lines = head_str.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?;
    let path = target.split('?').next().unwrap_or(target).to_owned();

    let mut authorization = None;
    let mut content_length = 0_usize;

    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let lower = name.trim().to_ascii_lowercase();
        let trimmed = value.trim();
        match lower.as_str() {
            "authorization" => authorization = Some(trimmed.to_owned()),
            "content-length" => {
                content_length = trimmed.parse::<usize>().ok()?;
            }
            _ => {}
        }
    }

    let body_prefix = buf[split_pos + 4..].to_vec();
    Some(ParsedHead {
        method,
        path,
        authorization,
        content_length,
        body_prefix,
    })
}

async fn read_exact_body(
    stream: &mut TcpStream,
    prefix: Vec<u8>,
    content_length: usize,
    read_timeout: Duration,
) -> Option<Vec<u8>> {
    if content_length > MAX_BODY_BYTES {
        return None;
    }
    let mut body = prefix;
    if body.len() >= content_length {
        body.truncate(content_length);
        return Some(body);
    }
    body.reserve(content_length - body.len());
    let mut chunk = [0_u8; 2048];
    while body.len() < content_length {
        let remaining = content_length - body.len();
        let to_read = remaining.min(chunk.len());
        let read = tokio::time::timeout(read_timeout, stream.read(&mut chunk[..to_read]))
            .await
            .ok()?
            .ok()?;
        if read == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    Some(body)
}

async fn hit_test(registry: &Mutex<SurfaceRegistryInner>, req: &HitTestRequest) -> Option<String> {
    let (tester, generation) = {
        let guard = registry.lock().ok()?;
        let entry = guard.surfaces.get(&req.surface_id)?;
        (Arc::clone(&entry.hit_tester), entry.metadata.generation)
    };
    let hit = tokio::time::timeout(HIT_TEST_TIMEOUT, tester.hit_test(req.local_x, req.local_y))
        .await
        .ok()??
        .normalized()?;

    // Navigation can precede prepaint, or a tab can disappear during CDP evaluation.
    let guard = registry.lock().ok()?;
    let entry = guard.surfaces.get(&req.surface_id)?;
    if generation != entry.metadata.generation
        || entry.state.context.lock().ok()?.revision != entry.metadata.context.revision
    {
        return None;
    }
    let mut metadata = entry.metadata.clone();
    let state = entry.state.clone();
    drop(guard);
    if metadata.context.document_url.is_some() && metadata.context.document_url != hit.url {
        // The renderer can already be in the next document before CEF reports its address.
        return None;
    }
    metadata.context.document_url.clone_from(&hit.url);
    let body = serde_json::to_string(&HitResponse { hit, metadata }).ok()?;
    (body.len() <= MAX_RESPONSE_BYTES && state.safe_to_publish(&body)).then_some(body)
}

async fn handle_connection(
    mut stream: TcpStream,
    expected_token: Arc<str>,
    registry: Arc<Mutex<SurfaceRegistryInner>>,
    read_timeout: Duration,
) {
    let Some(head) = read_request_head(&mut stream, read_timeout).await else {
        return;
    };

    let authorized = head
        .authorization
        .as_deref()
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), expected_token.as_bytes()));

    if !authorized {
        let response = build_http_response(
            401,
            "Unauthorized",
            Some("application/json; charset=utf-8"),
            &json_error_body("Unauthorized"),
        );
        let _ = stream.write_all(&response).await;
        let _ = stream.shutdown().await;
        return;
    }

    let response = match (head.method.as_str(), head.path.as_str()) {
        ("POST", "/hit-test") => {
            if head.content_length > MAX_BODY_BYTES {
                build_http_response(
                    413,
                    "Payload Too Large",
                    Some("application/json; charset=utf-8"),
                    &json_error_body("Request payload too large"),
                )
            } else {
                match read_exact_body(
                    &mut stream,
                    head.body_prefix,
                    head.content_length,
                    read_timeout,
                )
                .await
                {
                    None => build_http_response(
                        400,
                        "Bad Request",
                        Some("application/json; charset=utf-8"),
                        &json_error_body("Incomplete request body"),
                    ),
                    Some(raw_body) => match serde_json::from_slice::<HitTestRequest>(&raw_body) {
                        Err(err) => build_http_response(
                            400,
                            "Bad Request",
                            Some("application/json; charset=utf-8"),
                            &json_error_body(&format!("Invalid hit-test payload: {err}")),
                        ),
                        Ok(req) if !req.local_x.is_finite() || !req.local_y.is_finite() => {
                            build_http_response(
                                400,
                                "Bad Request",
                                Some("application/json; charset=utf-8"),
                                &json_error_body("Non-finite coordinates"),
                            )
                        }
                        Ok(req) => match hit_test(&registry, &req).await {
                            Some(body) => build_http_response(
                                200,
                                "OK",
                                Some("application/json; charset=utf-8"),
                                body.as_bytes(),
                            ),
                            None => build_http_response(204, "No Content", None, &[]),
                        },
                    },
                }
            }
        }
        _ => build_http_response(
            404,
            "Not Found",
            Some("application/json; charset=utf-8"),
            &json_error_body("Not found"),
        ),
    };

    let _ = stream.write_all(&response).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct MockHitTester {
        reply: Option<HitTestResult>,
    }

    impl SurfaceHitTester for MockHitTester {
        fn hit_test(&self, _local_x: f64, _local_y: f64) -> HitTestFuture {
            let reply = self.reply.clone();
            Box::pin(async move { reply })
        }
    }

    fn web_hit() -> Value {
        let frame = serde_json::json!({"x":100.5, "y":120.0, "width":200.0, "height":40.0});
        serde_json::json!({
            "tag":"button", "selector":"#buy", "frame":frame, "frameCoordinateSpace":"surface",
            "url":"https://alice:PRIVATE@example.test/a%20b?%74oken=SECRET&page=2#private",
            "webAnchor": {
                "version":1, "pathname":"/a%20b", "selector":"#buy", "tag":"button",
                "shadowPath":["#card"], "boundingBox":frame, "x":15.05, "y":450.0,
                "fx":0.25, "fy":0.75, "scrollX":0.0, "scrollY":300.0,
                "viewportWidth":1000.0, "viewportHeight":600.0, "isFixed":true,
                "connAnchor":{"selector":"#untrusted"}
            }
        })
    }

    fn normalized_hit(value: Value) -> Option<Value> {
        let hit: HitTestResult = serde_json::from_value(value).unwrap();
        Some(serde_json::to_value(hit.normalized()?).unwrap())
    }

    #[test]
    fn web_anchor_serializes_css_geometry_and_derives_the_conn_mac_projection() {
        let mut input = web_hit();
        let reply = normalized_hit(input.clone()).unwrap();
        assert_eq!(reply["url"], "https://example.test/a%20b?page=2");
        assert!(!reply.to_string().contains("SECRET"));
        let anchor = &mut input["webAnchor"];
        anchor["connAnchor"] = serde_json::json!({
            "v":1, "selector":"#card >>> #buy", "fx":0.25, "fy":0.75
        });
        assert_eq!(&reply["webAnchor"], anchor);
    }

    #[test]
    fn every_positional_segment_requires_verification_text() {
        for (field, part) in [
            ("selector", serde_json::json!("button:nth-child(2)")),
            (
                "shadowPath",
                serde_json::json!(["card-item:nth-of-type(3)"]),
            ),
            (
                "framePath",
                serde_json::json!(["div:nth-child(1) >>> #checkout"]),
            ),
        ] {
            let mut input = web_hit();
            input["webAnchor"][field] = part;
            assert!(
                normalized_hit(input.clone())
                    .unwrap()
                    .get("webAnchor")
                    .is_none()
            );
            input["webAnchor"]["text"] = serde_json::json!("Buy Pro");
            let reply = normalized_hit(input).unwrap();
            assert_eq!(reply["webAnchor"]["text"], "Buy Pro");
            assert_eq!(
                reply["webAnchor"].get("connAnchor").is_none(),
                field == "framePath"
            );
        }
    }

    #[test]
    fn non_unique_or_unusable_anchors_leave_the_dom_selector_intact() {
        let closed = serde_json::json!({"shadowRoots":[{"shadowRootType":"closed"}]});
        for description in [Some(&closed), None] {
            let hit = cdp_hit(web_hit(), description).unwrap();
            assert!(hit.web_anchor.is_none());
            assert_eq!(hit.selector.as_deref(), Some("#buy"));
        }
        for candidate in [Value::Null, serde_json::json!({"version":2}), {
            let mut anchor = web_hit()["webAnchor"].take();
            anchor["pathname"] = serde_json::json!("/a%20b?token=SECRET");
            anchor
        }] {
            let mut input = web_hit();
            input["webAnchor"] = candidate;
            let reply = normalized_hit(input).unwrap();
            assert_eq!(reply["selector"], "#buy");
            assert!(reply.get("webAnchor").is_none());
        }
    }

    #[test]
    fn web_anchor_rejects_reflected_credentials_and_bridge_tokens() {
        let mut frame = web_hit();
        frame["frameUrls"] = serde_json::json!(["https://example.test/frame?access_token=A%2FB+C"]);
        frame["webAnchor"]["shadowPath"] = serde_json::json!(["#A/B C"]);
        assert!(cdp_hit(frame, Some(&serde_json::json!({}))).is_none());
        for secret in ["SECRET", "PRIVATE", "alice"] {
            let mut input = web_hit();
            input["webAnchor"]["shadowPath"] = serde_json::json!([format!("#card-{secret}")]);
            assert!(normalized_hit(input).is_none());
        }
        let mut input = web_hit();
        input["webAnchor"]["framePath"] = serde_json::json!(["iframe:nth-child(2)"]);
        input["webAnchor"]["text"] = serde_json::json!("reflected BRIDGE_CREDENTIAL");
        let body = normalized_hit(input).unwrap().to_string();
        let state = SurfaceState::web_panel("panel".into(), false, Some("BRIDGE_CREDENTIAL"));
        assert!(!state.safe_to_publish(&body));
    }

    #[test]
    fn credentials_never_reach_annotator() {
        let url = "http://user:SYNTHETIC_SECRET@127.0.0.1:5173/panels/orbit?bridge=local&token=SYNTHETIC_SECRET&page=2&sort=a%20b&monkey=1#SYNTHETIC_SECRET";
        assert_eq!(
            sanitize_url(url).as_deref(),
            Some("http://127.0.0.1:5173/panels/orbit?page=2&sort=a%20b&monkey=1")
        );
        for name in [
            "auth",
            "authorization",
            "key",
            "secret",
            "password",
            "passwd",
            "pwd",
            "bearer",
            "session",
            "session_id",
            "sid",
            "code",
            "sig",
            "signature",
            "jwt",
            "nonce",
            "state",
            "X-Amz-Date",
            "X-Goog-Algorithm",
            "api-key",
            "accessKey",
            "privateKey",
            "clientSecret",
            "credential",
            "credentials",
            "bridge_token",
            "custom_key",
            "db-password",
            "%74oken",
            "%20AuTh%20",
            "%FF",
            "invalid%zz",
        ] {
            let url = format!("https://example.test/a?x=1&{name}=SYNTHETIC_SECRET&x=2");
            assert_eq!(
                sanitize_url(&url).as_deref(),
                Some("https://example.test/a?x=1&x=2"),
                "{name}"
            );
        }
        for url in [
            "not a url",
            "javascript:alert(1)",
            "data:text/html,SYNTHETIC_SECRET",
        ] {
            assert_eq!(sanitize_url(url), None);
        }
        assert_eq!(
            sanitize_url("about:blank#hidden").as_deref(),
            Some("about:blank")
        );
        assert_eq!(
            sanitize_url("file:///tmp/test?ok#hidden").as_deref(),
            Some("file:///tmp/test?ok")
        );
    }

    #[test]
    fn long_urls_lose_the_query_before_truncating_the_encoded_path() {
        let route = "https://example.test/route/";
        assert_eq!(
            sanitize_url(&format!("{route}?q={}", "a".repeat(1000))).as_deref(),
            Some(route)
        );
        for remaining in 0..12 {
            let prefix = format!("{route}{}", "a".repeat(1000 - route.len() - remaining));
            let url = format!("{prefix}🌍?page=2");
            assert_eq!(sanitize_url(&url), Some(prefix));
        }
    }

    #[test]
    fn manifest_atomic_write_mode_0600_dedup_and_cleanup() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir should create");
        };
        let registry = SurfaceRegistry::new(tmp.path().to_path_buf(), 42424);
        let path = registry.manifest_path();

        assert!(
            !path.exists(),
            "manifest should not exist before any surface registers"
        );
        assert!(
            registry.server_endpoint().is_none(),
            "hit-test server should start lazily on first registration"
        );

        let tester: Arc<dyn SurfaceHitTester> = Arc::new(MockHitTester { reply: None });
        let state = SurfaceState::web_panel("api".into(), false, None);
        registry.upsert(
            "web-panel.api",
            Some("API Panel"),
            (
                Some(4711),
                SurfaceFrame {
                    x: 420.4,
                    y: 109.6,
                    width: 640.2,
                    height: 519.8,
                },
            ),
            &state,
            2,
            &tester,
        );

        assert!(path.is_file(), "manifest file should exist after upsert");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let Ok(meta) = std::fs::metadata(&path) else {
                panic!("manifest metadata should read");
            };
            assert_eq!(
                meta.permissions().mode() & 0o777,
                0o600,
                "manifest file must have mode 0600"
            );
        }

        let Ok(raw) = std::fs::read_to_string(&path) else {
            panic!("manifest should be readable UTF-8 JSON");
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            panic!("manifest should be valid JSON");
        };
        assert_eq!(
            parsed.get("pid").and_then(Value::as_u64),
            Some(42424),
            "manifest pid matches"
        );
        let Some(surfaces) = parsed.get("surfaces").and_then(Value::as_array) else {
            panic!("manifest surfaces array missing");
        };
        assert_eq!(surfaces.len(), 1, "one registered surface");
        let surface = &surfaces[0];
        assert_eq!(
            surface.get("id").and_then(Value::as_str),
            Some("web-panel.api"),
            "surface id matches"
        );
        assert_eq!(
            surface.get("label").and_then(Value::as_str),
            Some("API Panel"),
            "surface label matches"
        );
        assert_eq!(
            surface.get("windowId").and_then(Value::as_u64),
            Some(4711),
            "windowId matches"
        );
        assert_eq!(
            surface.get("frame"),
            Some(&serde_json::json!({
                "x": 420.0,
                "y": 110.0,
                "width": 640.0,
                "height": 520.0
            })),
            "frame is rounded to integer screen points"
        );
        let token = surface
            .get("token")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_eq!(token.len(), 64, "token is 32 random bytes hex-encoded");
        let hit_url = surface
            .get("hitTestUrl")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            hit_url.starts_with("http://127.0.0.1:") && hit_url.ends_with("/hit-test"),
            "hitTestUrl must be loopback /hit-test endpoint: {hit_url}"
        );

        // Verify dedup: overwrite file with sentinel bytes, call upsert with a frame that rounds
        // to the exact same integer rect, and verify zero disk I/O occurred.
        let sentinel = b"{\"dedup\":\"untouched\"}";
        assert!(
            std::fs::write(&path, sentinel).is_ok(),
            "writing sentinel should succeed"
        );
        registry.upsert(
            "web-panel.api",
            Some("API Panel"),
            (
                Some(4711),
                SurfaceFrame {
                    x: 419.6,
                    y: 110.4,
                    width: 639.7,
                    height: 520.3,
                },
            ),
            &state,
            2,
            &tester,
        );
        let Ok(after_same) = std::fs::read(&path) else {
            panic!("sentinel file should still be readable");
        };
        assert_eq!(
            after_same.as_slice(),
            sentinel,
            "identical rounded frame update must not rewrite the manifest"
        );

        // Verify changed frame DOES rewrite atomically.
        registry.upsert(
            "web-panel.api",
            Some("API Panel"),
            (
                Some(4711),
                SurfaceFrame {
                    x: 450.0,
                    y: 110.0,
                    width: 640.0,
                    height: 520.0,
                },
            ),
            &state,
            2,
            &tester,
        );
        let Ok(after_move) = std::fs::read_to_string(&path) else {
            panic!("updated manifest should read");
        };
        assert!(
            after_move.contains("450"),
            "moved frame must rewrite manifest"
        );

        // Unregister removes the manifest file completely.
        registry.remove("web-panel.api");
        assert!(
            !path.exists(),
            "manifest must be deleted when all surfaces unregister"
        );
    }

    #[test]
    fn unchanged_frame_republishes_changes_and_rejects_stale_hits() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = SurfaceRegistry::new(tmp.path().to_owned(), 41414);
        let frame = SurfaceFrame {
            x: 0.,
            y: 0.,
            width: 100.,
            height: 100.,
        };
        let request: HitTestRequest = serde_json::from_value(serde_json::json!({
            "surfaceId": "tab", "localX": 1, "localY": 1
        }))
        .unwrap();
        let url = "https://example.test/a?token=SYNTHETIC_SECRET";
        let tester: Arc<dyn SurfaceHitTester> = Arc::new(MockHitTester {
            reply: Some(
                serde_json::from_value(serde_json::json!({
                    "tag": "div", "frame": frame, "frameCoordinateSpace": "surface", "url": url
                }))
                .unwrap(),
            ),
        });
        let mut last_generation = 0;
        let mut publish = |state: &SurfaceState, z_index| {
            registry.upsert(
                "tab",
                Some("Tab"),
                (Some(1), frame),
                state,
                z_index,
                &tester,
            );
            let manifest: Value =
                serde_json::from_slice(&std::fs::read(registry.manifest_path()).unwrap()).unwrap();
            let entry = &manifest["surfaces"][0];
            let generation = entry["generation"].as_u64().unwrap();
            assert!(generation > last_generation);
            last_generation = generation;
            let response = conn_ui::RT
                .block_on(hit_test(&registry.inner, &request))
                .unwrap();
            let body: Value = serde_json::from_str(&response).unwrap();
            for key in [
                "generation",
                "sessionId",
                "documentGeneration",
                "documentUrl",
                "zIndex",
                "surfaceKind",
                "panelId",
                "isPreviewRoute",
                "environmentId",
                "threadId",
            ] {
                assert_eq!(entry.get(key), body.get(key), "{key}");
            }
            body
        };

        let browser = SurfaceState::browser();
        browser.load_started(url);
        browser.set_browser_owner(Some(" nick-vm "), Some("thread:1"));
        let first = publish(&browser, 0);
        assert_eq!(first["surfaceKind"], "browser");
        assert_eq!(first["environmentId"], "nick-vm");
        assert_eq!(first["threadId"], "thread:1");
        assert!(first.get("panelId").is_none());
        assert_eq!(first["documentUrl"], "https://example.test/a");

        browser.set_browser_owner(Some("beast"), Some("thread:1"));
        assert!(
            conn_ui::RT
                .block_on(hit_test(&registry.inner, &request))
                .is_none()
        );
        assert_eq!(publish(&browser, 0)["environmentId"], "beast");
        browser.set_browser_owner(Some("beast"), Some("thread:2"));
        assert_eq!(publish(&browser, 0)["threadId"], "thread:2");
        assert_eq!(publish(&browser, 1)["zIndex"], 1);
        browser.address_changed("https://example.test/a#next");
        assert_eq!(publish(&browser, 1)["documentGeneration"], 1);
        browser.load_started(url);
        assert_eq!(publish(&browser, 1)["documentGeneration"], 2);
        registry.remove("tab");
        assert_eq!(publish(&browser, 1)["sessionId"], first["sessionId"]);

        let panel = SurfaceState::web_panel("linked-items-addon".into(), false, None);
        panel.load_started(url);
        let tasks = publish(&panel, 1);
        assert_eq!(tasks["panelId"], "linked-items-addon");
        assert_eq!(tasks["isPreviewRoute"], false);
        panel.invalidate();
        assert_eq!(publish(&panel, 1)["documentGeneration"], 1);
        let preview = SurfaceState::web_panel("linked-items-addon".into(), true, None);
        preview.load_started(url);
        assert_eq!(publish(&preview, 1)["isPreviewRoute"], true);

        let panel = SurfaceState::web_panel("orbit".into(), false, Some("SYNTHETIC_SECRET"));
        let reflected: Arc<dyn SurfaceHitTester> = Arc::new(MockHitTester {
            reply: Some(
                serde_json::from_value(serde_json::json!({
                    "tag": "div", "text": "token=SYNTHETIC_SECRET", "frame": frame,
                    "frameCoordinateSpace": "surface", "url": url
                }))
                .unwrap(),
            ),
        });
        registry.upsert("tab", Some("Tab"), (Some(1), frame), &panel, 1, &reflected);
        assert!(
            conn_ui::RT
                .block_on(hit_test(&registry.inner, &request))
                .is_none()
        );
    }

    #[test]
    fn navigation_during_hit_test_discards_the_dom_even_at_the_same_url() {
        #[derive(Debug)]
        struct Reload(SurfaceState);
        impl SurfaceHitTester for Reload {
            fn hit_test(&self, _: f64, _: f64) -> HitTestFuture {
                let state = self.0.clone();
                Box::pin(async move {
                    state.load_started("https://example.test/");
                    Some(serde_json::from_value(serde_json::json!({
                        "tag": "div", "url": "https://example.test/", "frameCoordinateSpace": "surface",
                        "frame": { "x": 0, "y": 0, "width": 10, "height": 10 }
                    })).unwrap())
                })
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let registry = SurfaceRegistry::new(tmp.path().to_owned(), 42425);
        let state = SurfaceState::browser();
        state.load_started("https://example.test/");
        let tester: Arc<dyn SurfaceHitTester> = Arc::new(Reload(state.clone()));
        let frame = SurfaceFrame {
            x: 0.,
            y: 0.,
            width: 100.,
            height: 100.,
        };
        registry.upsert("tab", None, (None, frame), &state, 0, &tester);
        let request = serde_json::from_value(serde_json::json!({
            "surfaceId": "tab", "localX": 1, "localY": 1
        }))
        .unwrap();
        assert!(
            conn_ui::RT
                .block_on(hit_test(&registry.inner, &request))
                .is_none()
        );
        assert_eq!(state.context.lock().unwrap().document_generation, 2);
    }

    #[gpui_kit::test]
    fn stacking_order_restarts_after_each_draw(cx: &mut gpui_kit::TestAppContext) {
        for _ in 0..2 {
            cx.update(|cx| {
                assert_eq!(next_z_index(cx), 0);
                assert_eq!(next_z_index(cx), 1);
            });
        }
    }

    #[test]
    fn hit_test_endpoint_auth_unknown_surface_and_valid_response() {
        let Ok(tmp) = tempfile::tempdir() else {
            panic!("tempdir should create");
        };
        // Parallel test load can delay the first read on the shared 2-worker runtime well past
        // the 250 ms production deadline; this test checks auth and responses, not that limit.
        let registry = SurfaceRegistry::with_read_timeout(
            tmp.path().to_path_buf(),
            51515,
            Duration::from_secs(10),
        );
        let state = SurfaceState::web_panel("api".into(), true, Some("SYNTHETIC_SECRET"));
        let raw_url =
            "http://127.0.0.1:5173/api?bridge=local&token=SYNTHETIC_SECRET&page=2#private";
        state.load_started(raw_url);
        let expected_hit = HitTestResult {
            tag: "button".to_owned(),
            web_anchor: None,
            selector: Some("#toolbar > button.send".to_owned()),
            element_path: None,
            id: Some("send-btn".to_owned()),
            classes: Some(vec!["btn".to_owned(), "send".to_owned()]),
            text: Some("Send Request".to_owned()),
            a11y_id: Some("api-send".to_owned()),
            component: Some("SendButton".to_owned()),
            file: Some("src/panels/ApiPanel.tsx".to_owned()),
            line: Some(42),
            url: Some(raw_url.to_owned()),
            frame_coordinate_space: "surface".to_owned(),
            frame: SurfaceFrame {
                x: 120.0,
                y: 24.0,
                width: 84.0,
                height: 32.0,
            },
        };
        let tester: Arc<dyn SurfaceHitTester> = Arc::new(MockHitTester {
            reply: Some(expected_hit),
        });
        registry.upsert(
            "web-panel.api",
            Some("API Panel"),
            (
                Some(99),
                SurfaceFrame {
                    x: 400.0,
                    y: 100.0,
                    width: 600.0,
                    height: 500.0,
                },
            ),
            &state,
            2,
            &tester,
        );

        let Some((url, token)) = registry.server_endpoint() else {
            panic!("hit-test server should be running after upsert");
        };

        let test_result: Result<(), String> = conn_ui::RT.block_on(async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(|e| format!("client build failed: {e}"))?;

            let payload = serde_json::json!({
                "surfaceId": "web-panel.api",
                "x": 520,
                "y": 130,
                "screenX": 520,
                "screenY": 130,
                "localX": 120,
                "localY": 30
            });

            // 1. Missing bearer token -> 401
            let missing = client
                .post(&url)
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("missing token request failed: {e}"))?;
            assert_eq!(
                missing.status().as_u16(),
                401,
                "missing bearer token must return 401"
            );

            // 2. Wrong bearer token -> 401
            let wrong = client
                .post(&url)
                .header("Authorization", "Bearer 0000deadbeef")
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("wrong token request failed: {e}"))?;
            assert_eq!(
                wrong.status().as_u16(),
                401,
                "wrong bearer token must return 401"
            );

            // 3. Unknown surfaceId -> 204
            let unknown = client
                .post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .json(&serde_json::json!({
                    "surfaceId": "does-not-exist",
                    "localX": 10,
                    "localY": 10,
                    "screenX": 410,
                    "screenY": 110
                }))
                .send()
                .await
                .map_err(|e| format!("unknown surface request failed: {e}"))?;
            assert_eq!(
                unknown.status().as_u16(),
                204,
                "unknown surfaceId must return 204 No Content"
            );

            // 4. Valid surfaceId -> 200 with surfaces.md-compliant JSON
            let ok = client
                .post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .json(&payload)
                .send()
                .await
                .map_err(|e| format!("valid hit-test request failed: {e}"))?;
            assert_eq!(
                ok.status().as_u16(),
                200,
                "valid hit-test must return 200 OK"
            );
            let body: Value = ok
                .json()
                .await
                .map_err(|e| format!("decode hit-test JSON failed: {e}"))?;

            let raw = std::fs::read_to_string(registry.manifest_path()).unwrap();
            let manifest: Value = serde_json::from_str(&raw).unwrap();
            let published = &manifest["surfaces"][0];
            assert!(!raw.contains("SYNTHETIC_SECRET"));
            assert!(!body.to_string().contains("SYNTHETIC_SECRET"));
            assert_eq!(body["url"], "http://127.0.0.1:5173/api?page=2");
            assert_eq!(body["documentUrl"], body["url"]);
            assert_eq!(body["surfaceKind"], "web-panel");
            assert_eq!(body["panelId"], "api");
            assert_eq!(body["isPreviewRoute"], true);
            assert_eq!(body["documentGeneration"], 1);
            assert_eq!(body["zIndex"], 2);
            assert!(body["generation"].as_u64().unwrap() > 0);
            assert!(uuid::Uuid::parse_str(body["sessionId"].as_str().unwrap()).is_ok());
            for key in [
                "sessionId",
                "generation",
                "documentGeneration",
                "documentUrl",
                "surfaceKind",
                "panelId",
                "isPreviewRoute",
                "zIndex",
            ] {
                assert_eq!(published[key], body[key], "{key}");
            }
            for key in ["environmentId", "threadId"] {
                assert!(published.get(key).is_none() && body.get(key).is_none());
            }
            assert_eq!(body["id"], "send-btn");
            assert_eq!(body["text"], "Send Request");
            assert_eq!(body["a11yId"], "api-send");
            assert_eq!(
                body.get("tag").and_then(Value::as_str),
                Some("button"),
                "tag field matches"
            );
            assert_eq!(
                body.get("selector").and_then(Value::as_str),
                Some("#toolbar > button.send"),
                "selector field matches"
            );
            assert_eq!(
                body.get("classes"),
                Some(&serde_json::json!(["btn", "send"])),
                "classes field matches"
            );
            assert_eq!(
                body.get("component").and_then(Value::as_str),
                Some("SendButton"),
                "component field matches"
            );
            assert_eq!(
                body.get("file").and_then(Value::as_str),
                Some("src/panels/ApiPanel.tsx"),
                "file field matches"
            );
            assert_eq!(
                body.get("line").and_then(Value::as_u64),
                Some(42),
                "line field matches"
            );
            assert_eq!(
                body.get("frameCoordinateSpace").and_then(Value::as_str),
                Some("surface"),
                "frameCoordinateSpace must be surface"
            );
            assert_eq!(
                body.get("frame"),
                Some(&serde_json::json!({
                    "x": 120.0,
                    "y": 24.0,
                    "width": 84.0,
                    "height": 32.0
                })),
                "frame matches"
            );
            Ok(())
        });

        assert!(
            test_result.is_ok(),
            "hit-test HTTP test failed: {test_result:?}"
        );
    }

    #[test]
    fn local_rect_converts_to_global_top_left_screen_coordinates() {
        // Primary display 1440x900; 1000x700 window at CG top-left (200, 100)
        // -> AppKit bottom-left y = 900 - (100 + 700) = 100.
        let primary_view = ScreenRect {
            x: 200.0,
            y: 100.0,
            width: 1000.0,
            height: 700.0,
        };
        let frame = local_rect_to_global_top_left(primary_view, 900.0, (400.0, 44.0, 600.0, 656.0));
        assert_eq!(
            frame,
            Some(SurfaceFrame {
                x: 600.0,
                y: 144.0,
                width: 600.0,
                height: 656.0,
            }),
            "primary display window-local rect converts to global top-left screen points"
        );

        // Secondary display (1920x1080) placed above primary (height 900):
        // window 1200x800 at CG (100, -1000) -> CG bottom = -200 -> AppKit y = 900 - (-200) = 1100.
        let upper_display_view = ScreenRect {
            x: 100.0,
            y: 1100.0,
            width: 1200.0,
            height: 800.0,
        };
        let upper_frame =
            local_rect_to_global_top_left(upper_display_view, 900.0, (500.0, 50.0, 700.0, 750.0));
        assert_eq!(
            upper_frame,
            Some(SurfaceFrame {
                x: 600.0,
                y: -950.0,
                width: 700.0,
                height: 750.0,
            }),
            "display above primary preserves negative CoreGraphics y coordinates"
        );

        // Secondary display to the left of primary with negative x.
        let left_display_view = ScreenRect {
            x: -1800.0,
            y: 50.0,
            width: 1200.0,
            height: 800.0,
        };
        let left_frame =
            local_rect_to_global_top_left(left_display_view, 900.0, (600.0, 44.0, 600.0, 756.0));
        assert_eq!(
            left_frame,
            Some(SurfaceFrame {
                x: -1200.0,
                y: 94.0,
                width: 600.0,
                height: 756.0,
            }),
            "display left of primary preserves negative x coordinates"
        );

        // Clipping to window content view and rejecting sub-2x2 rects.
        let clipped =
            local_rect_to_global_top_left(primary_view, 900.0, (-20.0, 600.0, 200.0, 200.0));
        assert_eq!(
            clipped,
            Some(SurfaceFrame {
                x: 200.0,
                y: 700.0,
                width: 180.0,
                height: 100.0,
            }),
            "surface rect is clipped to content view bounds"
        );
        assert_eq!(
            local_rect_to_global_top_left(primary_view, 900.0, (10.0, 10.0, 1.5, 100.0)),
            None,
            "surfaces narrower than 2pt are rejected"
        );
        assert_eq!(
            local_rect_to_global_top_left(primary_view, 900.0, (f32::NAN, 10.0, 100.0, 100.0)),
            None,
            "non-finite coordinates are rejected"
        );
    }
}
