//! The engine's own streams, below [`VENDOR_PATH`]: video, events, screenshots, input and stream tuning of one device.
//!
//! The engine runs shell commands for whoever reaches it, so only listed paths pass, spelled exactly, and the relay writes
//! each request anew from the few fields it knows. WebRTC is not among them: its media flows outside the relay, which
//! could not end it when the viewer loses access.
use std::{
    net::SocketAddrV4,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use http_body_util::{BodyExt as _, Limited};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderValue},
};
use hyper_util::rt::TokioIo;
use orbit_proto::device_relay::{DevicePlatform, VENDOR_PATH};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio_util::sync::WaitForCancellationFutureOwned;

use super::{
    Admitted, Body, BoxError, ENGINE, INVALID, METHOD, NOT_FOUND, Need, Refused, UNAVAILABLE,
    handshake, switching, tools, whole,
};

/// Every body a listed path takes is a few settings.
const MAX_REQUEST: usize = 8 * 1024;
/// How long a client may take to send it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the engine may take to begin its answer. It may first have to attach to the device.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);

/// An admissible request for the engine, which gets this and nothing else a client sent.
#[derive(Debug)]
pub(super) struct Route {
    pub(super) need: Need,
    platform: DevicePlatform,
    kind: Kind,
    /// The path and query the engine gets.
    target: Uri,
}

/// What a path serves.
#[derive(Debug, Clone, Copy)]
enum Kind {
    /// An answer or a stream to read.
    Get,
    /// A picture, taken by a `POST` without a body.
    Screenshot,
    /// Settings to read, or to change with a body of their own.
    Tuning(Settings),
    /// A WebSocket, which carries input.
    Input,
}

/// The settings a body may hold.
#[derive(Debug, Clone, Copy)]
enum Settings {
    Mode,
    Encoding,
    Fold,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StreamMode {
    mode: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoder: Option<Encoder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    grpc_image_mode: Option<ImageMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_source: Option<InputSource>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Source {
    Scrcpy,
    GrpcScreenshot,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Encoder {
    Software,
    Hardware,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum ImageMode {
    Png,
    Mmap,
    Rgb888,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum InputSource {
    Scrcpy,
    Grpc,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct StreamSettings {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_dimension: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    h264_bitrate: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    h264_fps: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Fold {
    #[serde(skip_serializing_if = "Option::is_none")]
    posture: Option<Posture>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hinge_angle: Option<f64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Posture {
    Closed,
    Opened,
}

impl Settings {
    /// The one method that changes them.
    fn method(self) -> Method {
        match self {
            Self::Mode => Method::PUT,
            Self::Encoding => Method::PATCH,
            Self::Fold => Method::POST,
        }
    }

    /// Reads the known settings of `body` and writes them anew.
    fn rebuild(self, body: &[u8]) -> Result<Bytes, Refused> {
        fn known<T: DeserializeOwned + Serialize>(body: &[u8]) -> Option<Bytes> {
            let settings: T = serde_json::from_slice(body).ok()?;
            serde_json::to_vec(&settings).ok().map(Bytes::from)
        }
        match self {
            Self::Mode => known::<StreamMode>(body),
            Self::Encoding => known::<StreamSettings>(body),
            Self::Fold => known::<Fold>(body),
        }
        .ok_or(INVALID)
    }
}

/// Admits one listed path, as the engine spells it, that names one simulator or emulator.
pub(super) fn route(method: &Method, uri: &Uri, upgrade: bool) -> Result<Route, Refused> {
    use DevicePlatform::{Android, Ios};
    let path = uri
        .path()
        .strip_prefix(VENDOR_PATH)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or(NOT_FOUND)?;
    let segments: Vec<&str> = path.split('/').collect();
    // The fields a path takes besides its device, all numbers.
    let (platform, kind, helper, fields): (_, _, _, &[&str]) = match (upgrade, segments.as_slice())
    {
        (true, ["serve-sim", "helper", "ws"]) => (Ios, Kind::Input, None, &[]),
        (true, ["serve-emu", "ws"]) => (Android, Kind::Input, None, &["frame-meta", "video"]),
        (false, ["serve-sim", "api" | "appstate"]) => (Ios, Kind::Get, None, &[]),
        (
            false,
            ["serve-sim", "api", "event-log"] | ["serve-sim", "api", "event-log", "events"],
        ) => (Ios, Kind::Get, None, &["limit", "since"]),
        (
            false,
            [
                "serve-sim",
                "helper",
                device,
                "stream.mjpeg" | "stream.avcc" | "config" | "health" | "ax" | "foreground",
            ]
            | [
                "serve-sim",
                "helper",
                device,
                "panel",
                "1" | "3",
                "stream.avcc",
            ],
        ) => (Ios, Kind::Get, Some(*device), &[]),
        (false, ["serve-sim", "api", "screenshot"]) => (Ios, Kind::Screenshot, None, &[]),
        (false, ["serve-emu", "api" | "health"] | ["serve-emu", "api", "accessibility"]) => {
            (Android, Kind::Get, None, &[])
        }
        (false, ["serve-emu", "api", "screenshot"]) => (Android, Kind::Screenshot, None, &[]),
        (
            false,
            [
                "serve-emu",
                "api",
                setting @ ("stream-mode" | "stream-settings" | "fold"),
            ],
        ) => {
            let settings = match *setting {
                "stream-mode" => Settings::Mode,
                "stream-settings" => Settings::Encoding,
                _ => Settings::Fold,
            };
            (Android, Kind::Tuning(settings), None, &[])
        }
        _ => return Err(NOT_FOUND),
    };
    let reads = matches!(*method, Method::GET | Method::HEAD);
    let need = match kind {
        Kind::Input if *method == Method::GET => Need::Control,
        Kind::Tuning(settings) if *method == settings.method() => Need::Control,
        Kind::Get | Kind::Tuning(_) if reads => Need::Watch,
        Kind::Screenshot if *method == Method::POST => Need::Watch,
        _ => return Err(METHOD),
    };
    let query = uri.query().unwrap_or_default();
    Ok(Route {
        need,
        platform,
        kind,
        target: target(platform, path, helper, fields, query)?,
    })
}

/// Writes the engine's path and query from the device and the known `fields` alone. A client's other fields, a Conn
/// Server's ticket among them, stay here.
///
/// The engine picks a device itself when a request names none, and could pick a phone on a cable. So each request names
/// exactly one, and it is a simulator or an emulator.
fn target(
    platform: DevicePlatform,
    path: &str,
    helper: Option<&str>,
    fields: &[&str],
    query: &str,
) -> Result<Uri, Refused> {
    let mut url = reqwest::Url::parse("http://localhost").map_err(|_| INVALID)?;
    url.set_query(Some(query));
    // Read decoded, as the engine does, so no spelling hides a field.
    let given: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    let mut named = given
        .iter()
        .filter(|(name, _)| name == "device")
        .map(|(_, value)| value.as_str())
        .chain(helper);
    let device = named.next().ok_or(INVALID)?;
    if !tools::is_virtual(platform, device) || named.any(|other| other != device) {
        return Err(INVALID);
    }
    let mut query = Vec::new();
    if helper.is_none() {
        query.push(format!("device={device}"));
    }
    for field in fields {
        if let Some((_, value)) = given.iter().find(|(name, _)| name == field) {
            let value: u32 = value.parse().map_err(|_| INVALID)?;
            query.push(format!("{field}={value}"));
        }
    }
    let query = if query.is_empty() {
        String::new()
    } else {
        format!("?{}", query.join("&"))
    };
    format!("/vendor/{path}{query}")
        .parse()
        .map_err(|_| INVALID)
}

impl Admitted {
    /// Passes the request to the engine and streams its answer back, or joins the two WebSockets.
    pub(super) async fn forward(
        self,
        route: Route,
        mut request: Request<Incoming>,
    ) -> Result<Response<Body>, Refused> {
        if !self.relay.ready(route.platform) {
            return Err(UNAVAILABLE);
        }
        let engine = self.permit.endpoints.engine;
        let mut forwarded = Request::builder()
            .method(request.method())
            .uri(route.target)
            .header(header::HOST, engine.to_string());
        if matches!(route.kind, Kind::Input) {
            let key = handshake(request.method(), request.headers())?;
            forwarded = forwarded
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "upgrade")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, key);
            let client = hyper::upgrade::on(&mut request);
            let answer = send(engine, forwarded, whole(Bytes::new())).await?;
            let accept = answer.headers().get(header::SEC_WEBSOCKET_ACCEPT).cloned();
            let accept = accept
                .filter(|_| answer.status() == StatusCode::SWITCHING_PROTOCOLS)
                .ok_or(ENGINE)?;
            let engine = hyper::upgrade::on(answer);
            let (cut, slot) = (self.cut, self.slot);
            tokio::spawn(async move {
                let _slot = slot;
                let join = async {
                    let (client, engine) = tokio::try_join!(client, engine)?;
                    let _ = tokio::io::copy_bidirectional(
                        &mut TokioIo::new(client),
                        &mut TokioIo::new(engine),
                    )
                    .await;
                    Ok::<_, hyper::Error>(())
                };
                tokio::select! {
                    () = cut.cancelled() => {}
                    _ = join => {}
                }
            });
            return Ok(switching(accept));
        }
        // Read in any case, so that the answer reaches a client that sent one for nothing.
        let sent = Limited::new(request.into_body(), MAX_REQUEST).collect();
        let sent = tokio::time::timeout(REQUEST_TIMEOUT, sent)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(INVALID)?
            .to_bytes();
        let body = match route.kind {
            Kind::Tuning(settings) if route.need == Need::Control => {
                forwarded = forwarded.header(header::CONTENT_TYPE, "application/json");
                settings.rebuild(&sent)?
            }
            _ => Bytes::new(),
        };
        let (mut parts, body) = send(engine, forwarded, whole(body)).await?.into_parts();
        for name in [
            header::CONNECTION,
            header::TRANSFER_ENCODING,
            header::CONTENT_ENCODING,
            header::SET_COOKIE,
        ] {
            parts.headers.remove(name);
        }
        parts.headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store, no-transform"),
        );
        // The request to the engine had its own connection.
        parts.extensions.clear();
        let body = Stream {
            body,
            ended: Box::pin(self.cut.cancelled_owned()),
        };
        Ok(Response::from_parts(parts, body.boxed()))
    }
}

async fn send(
    engine: SocketAddrV4,
    request: hyper::http::request::Builder,
    body: Body,
) -> Result<Response<Incoming>, Refused> {
    let request = request.body(body).map_err(|_| INVALID)?;
    tokio::time::timeout(ANSWER_TIMEOUT, tools::send(engine, request))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(ENGINE)
}

/// The engine's answer, chunk by chunk. It breaks off once the connection is cut, also while the engine is silent.
struct Stream {
    body: Incoming,
    ended: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl hyper::body::Body for Stream {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        if self.ended.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Some(Err("the connection was cut".into())));
        }
        Pin::new(&mut self.body)
            .poll_frame(cx)
            .map_err(BoxError::from)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
