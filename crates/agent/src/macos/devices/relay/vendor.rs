//! The engine's own streams, below [`VENDOR_PATH`]: video, events, screenshots, input and stream tuning of one device.
//!
//! The engine runs shell commands for whoever reaches it, so only listed paths pass, spelled exactly. WebRTC is not among
//! them: its media flows outside the relay, which could not end it when the viewer loses access.
use std::{
    net::SocketAddrV4,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use http_body_util::{BodyExt as _, Empty, Limited};
use hyper::{
    Method, Request, Response, StatusCode, Uri,
    body::{Bytes, Frame, Incoming, SizeHint},
    header::{self, HeaderName, HeaderValue},
};
use hyper_util::rt::TokioIo;
use orbit_proto::device_relay::{DevicePlatform, VENDOR_PATH};
use tokio_util::sync::WaitForCancellationFutureOwned;

use super::{
    Admitted, Body, BoxError, ENGINE, INVALID, METHOD, NOT_FOUND, Need, Refused, UNAVAILABLE,
    handshake, switching, tools,
};

/// Every body the listed paths take is a few settings.
const MAX_REQUEST: usize = 64 * 1024;
/// How long the engine may take to begin its answer. It may first have to attach to the device.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(60);
/// What the engine sees of a request's headers.
const FORWARDED: [HeaderName; 3] = [
    header::ACCEPT,
    header::CONTENT_TYPE,
    HeaderName::from_static("last-event-id"),
];
/// Query fields that authorize or address a Conn Server. A client may still send them.
const PRIVATE_QUERY: [&str; 3] = ["wsTicket", "hostId", "token"];

/// An admissible request for the engine.
#[derive(Debug)]
pub(super) struct Route {
    pub(super) need: Need,
    platform: DevicePlatform,
    upgrade: bool,
    /// The path and query the engine gets.
    target: Uri,
}

/// Which methods a path takes, and what a changing one needs.
enum Takes {
    Get,
    /// Any method. Only `GET` and `HEAD` are for viewers.
    Tuning,
    /// Any method, for viewers too.
    Any,
    /// A WebSocket, which carries input.
    Input,
}

/// Admits one listed path, as the engine spells it, that names one simulator or emulator.
pub(super) fn route(method: &Method, uri: &Uri, upgrade: bool) -> Result<Route, Refused> {
    let path = uri
        .path()
        .strip_prefix(VENDOR_PATH)
        .and_then(|rest| rest.strip_prefix('/'))
        .ok_or(NOT_FOUND)?;
    let segments: Vec<&str> = path.split('/').collect();
    let (platform, takes, helper) = match (upgrade, segments.as_slice()) {
        (true, ["serve-sim", "helper", "ws"]) => (DevicePlatform::Ios, Takes::Input, None),
        (true, ["serve-emu", "ws"]) => (DevicePlatform::Android, Takes::Input, None),
        (
            false,
            ["serve-sim", "api" | "appstate"]
            | ["serve-sim", "api", "event-log"]
            | ["serve-sim", "api", "event-log", "events"],
        ) => (DevicePlatform::Ios, Takes::Get, None),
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
        ) => (DevicePlatform::Ios, Takes::Get, Some(*device)),
        (false, ["serve-sim", "api", "screenshot"]) => (DevicePlatform::Ios, Takes::Any, None),
        (false, ["serve-emu", "api" | "health"] | ["serve-emu", "api", "accessibility"]) => {
            (DevicePlatform::Android, Takes::Get, None)
        }
        (false, ["serve-emu", "api", "screenshot"]) => (DevicePlatform::Android, Takes::Any, None),
        (
            false,
            [
                "serve-emu",
                "api",
                "stream-mode" | "stream-settings" | "fold",
            ],
        ) => (DevicePlatform::Android, Takes::Tuning, None),
        _ => return Err(NOT_FOUND),
    };
    let reads = matches!(*method, Method::GET | Method::HEAD);
    let need = match takes {
        Takes::Input if *method == Method::GET => Need::Control,
        Takes::Tuning if !reads => Need::Control,
        Takes::Get | Takes::Tuning if reads => Need::Watch,
        Takes::Any => Need::Watch,
        _ => return Err(METHOD),
    };
    Ok(Route {
        need,
        platform,
        upgrade,
        target: target(platform, path, helper, uri.query().unwrap_or_default())?,
    })
}

/// The engine picks a device itself when a request names none, and could pick a phone on a cable. So each request names
/// exactly one, and it is a simulator or an emulator.
fn target(
    platform: DevicePlatform,
    path: &str,
    helper: Option<&str>,
    query: &str,
) -> Result<Uri, Refused> {
    let mut url = reqwest::Url::parse("http://localhost").map_err(|_| INVALID)?;
    url.set_query(Some(query));
    // Read decoded, as the engine does, so no spelling hides a field.
    let fields: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| !PRIVATE_QUERY.contains(&&**name))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut named = fields
        .iter()
        .filter(|(name, _)| name == "device")
        .map(|(_, value)| value.as_str())
        .chain(helper);
    let device = named.next().ok_or(INVALID)?;
    if !tools::is_virtual(platform, device) || named.any(|other| other != device) {
        return Err(INVALID);
    }
    url.set_path(&format!("/vendor/{path}"));
    url.set_query(None);
    if !fields.is_empty() {
        url.query_pairs_mut().extend_pairs(&fields);
    }
    let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
    format!("{}{query}", url.path())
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
        if route.upgrade {
            let key = handshake(request.method(), request.headers())?;
            forwarded = forwarded
                .header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "upgrade")
                .header(header::SEC_WEBSOCKET_VERSION, "13")
                .header(header::SEC_WEBSOCKET_KEY, key);
            let client = hyper::upgrade::on(&mut request);
            let empty = Empty::new().map_err(|never| match never {}).boxed();
            let answer = send(engine, forwarded, empty).await?;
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
        for name in FORWARDED {
            if let Some(value) = request.headers().get(&name) {
                forwarded = forwarded.header(name, value);
            }
        }
        let body = Limited::new(request.into_body(), MAX_REQUEST).boxed();
        let (mut parts, body) = send(engine, forwarded, body).await?.into_parts();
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
