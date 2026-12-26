//! A Mac's device relay: the engine's video, events and input of one simulator or emulator, and the typed requests.
//!
//! The relay (`conn_hub_api::contract::device_relay`) listens on the Mac's WireGuard address. The Hub signs one token
//! per connection, sent as its bearer and spent by it. [`DeviceHubAccess`] is that one connection's permission: every
//! call here takes it by value, so a second connection needs another token.

pub mod input;
pub mod mjpeg;
pub mod relay;
pub mod sse;
pub mod video;

use std::fmt;

use conn_hub_api::contract::device_relay;
use reqwest::header::{AUTHORIZATION, CACHE_CONTROL, HeaderMap, HeaderValue};
use thiserror::Error;
use url::Url;

pub use conn_hub_api::contract::device_relay::{DevicePlatform, RelayError};

pub use self::input::{
    DeviceInputCommand, DeviceInputEvent, DeviceOrientation, DeviceScreenConfig, HardwareButton,
    IOS_MSG_BUTTON, IOS_MSG_HINGE, IOS_MSG_KEY, IOS_MSG_ORIENTATION, IOS_MSG_TOUCH,
    IOS_TAG_CONTROL_REPLY, IOS_TAG_INPUT_ADMITTED, IOS_TAG_SCREEN_CONFIG, IosServerPacket,
    KeyPhase, TouchPhase, android_keycode_for_key, chunk_android_text, decode_ios_server_packet,
    device_input_ws_url, encode_android_command, encode_ios_button, encode_ios_hinge,
    encode_ios_key, encode_ios_orientation, encode_ios_touch, encode_tagged_json,
    hid_usage_for_key, prime_ios_helper, raw_ios_point, run_device_input_ws,
};
pub use self::mjpeg::{MjpegParser, mjpeg_stream_url, stream_mjpeg_frames};
pub use self::relay::{RelayDevice, launch_app, list_devices, open_device, shutdown_device};
pub use self::sse::{
    DEVICE_EVENT_LOG_LIMIT, DeviceEventLogEntry, DeviceForegroundInfo, SseEvent, SseParser,
    append_device_event_log, capture_device_screenshot, stream_device_event_log,
    stream_device_foreground,
};
pub use self::video::{
    AvccChunk, AvccConfig, AvccDemuxer, HvccConfig, ParsedAnnexBAccessUnit, SEMU_FLAG_KEY,
    SEMU_HEADER_BYTES, SEMU_MAGIC, SemuPacket, annex_b_to_avcc, avcc_stream_url,
    normalize_avcc_to_4byte_lengths, parse_avcc_record, parse_hvcc_record, parse_semu_packet,
    split_annex_b_nals, stream_avcc_chunks,
};

use crate::ClientError;

/// Which of the engine's servers streams a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeviceHubVendor {
    /// iOS simulators: `serve-sim`.
    ServeSim,
    /// Android emulators: `serve-emu`.
    ServeEmu,
}

impl DeviceHubVendor {
    /// The server for `platform`.
    #[must_use]
    pub const fn for_device(platform: DevicePlatform) -> Self {
        match platform {
            DevicePlatform::Ios => Self::ServeSim,
            DevicePlatform::Android => Self::ServeEmu,
        }
    }

    /// Its path segment below the relay's vendor path.
    #[must_use]
    pub const fn segment(self) -> &'static str {
        match self {
            Self::ServeSim => "serve-sim",
            Self::ServeEmu => "serve-emu",
        }
    }
}

/// Why a connection to the relay failed or ended. No variant carries a token.
#[derive(Debug, Error)]
pub enum DeviceHubError {
    #[error("invalid device relay url: {0}")]
    InvalidUrl(#[from] ClientError),
    /// `401`: the token was spent, expired, or older than the Mac's grant. Another one may work.
    #[error("the Mac refused this connection's token")]
    Unauthorized,
    /// `403`: the token's scope does not allow the request.
    #[error("this connection is not allowed to do that on the Mac")]
    Forbidden,
    /// `409` from a video stream: the engine has the device on WebRTC, which the relay does not pass.
    #[error("the device streams over WebRTC only")]
    TransportLocked,
    #[error("the Mac answered HTTP {0}")]
    HttpStatus(u16),
    /// The relay answered a typed request with its reason.
    #[error("{}", relay_error_text(*.0))]
    Refused(RelayError),
    #[error("the device returned an empty screenshot")]
    EmptyResponse,
    #[error("the Mac did not answer in time")]
    TimedOut,
    #[error("the connection to the Mac failed: {0}")]
    Network(String),
}

const fn relay_error_text(error: RelayError) -> &'static str {
    match error {
        RelayError::Invalid => "the Mac did not understand the request",
        RelayError::ScopeRequired => "this connection is not allowed to do that on the Mac",
        RelayError::PlatformUnavailable => "the device's platform is not ready on the Mac",
        RelayError::DeviceNotFound => "the device is no longer on the Mac",
        RelayError::DeviceStopped => "the device is not running",
        RelayError::SessionNotFound => "the device session ended",
        RelayError::Failed => "the device refused or failed",
    }
}

impl DeviceHubError {
    /// The error of an answer with `status`, or `None` for a successful one.
    fn of_status(status: u16) -> Option<Self> {
        match status {
            200..=299 => None,
            401 => Some(Self::Unauthorized),
            403 => Some(Self::Forbidden),
            other => Some(Self::HttpStatus(other)),
        }
    }

    fn network(error: reqwest::Error) -> Self {
        // The URL adds nothing a person can use.
        Self::Network(error.without_url().to_string())
    }

    /// Whether the same request with a fresh token may work.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Unauthorized
                | Self::TimedOut
                | Self::Network(_)
                | Self::HttpStatus(500..=599)
                | Self::Refused(RelayError::PlatformUnavailable | RelayError::Failed)
        )
    }
}

/// The permission for one connection to a Mac's relay. Spent by the call that takes it.
pub struct DeviceHubAccess {
    relay: Url,
    token: String,
}

impl fmt::Debug for DeviceHubAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceHubAccess")
            .field("relay", &self.relay.as_str())
            .finish_non_exhaustive()
    }
}

impl DeviceHubAccess {
    /// `token` for one connection to the relay at the origin `relay`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Connection`] unless `relay` is `http`, and [`ClientError::Auth`] when `token` cannot be
    /// a bearer.
    pub fn new(relay: Url, token: String) -> Result<Self, ClientError> {
        if relay.scheme() != "http" || !relay.has_host() {
            return Err(ClientError::Connection(
                "unsupported device relay address".to_owned(),
            ));
        }
        let access = Self { relay, token };
        if access.token.trim().is_empty() || access.bearer().is_none() {
            return Err(ClientError::Auth("unusable device token".to_owned()));
        }
        Ok(access)
    }

    fn bearer(&self) -> Option<HeaderValue> {
        let mut value = HeaderValue::from_str(&format!("Bearer {}", self.token)).ok()?;
        value.set_sensitive(true);
        Some(value)
    }

    /// The headers of the one request.
    #[must_use]
    pub fn headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        if let Some(bearer) = self.bearer() {
            headers.insert(AUTHORIZATION, bearer);
        }
        headers
    }

    /// The URL of `path` with `query`.
    fn url(&self, path: &str, query: &[(&str, &str)]) -> Result<Url, ClientError> {
        let mut url = self.relay.join(path)?;
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query);
        }
        Ok(url)
    }

    /// The HTTP URL of `path` on `vendor`'s server.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidUrl`] if the combined URL cannot be parsed.
    pub fn vendor_http_url(
        &self,
        vendor: DeviceHubVendor,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Url, ClientError> {
        let path = format!(
            "{}/{}/{}",
            device_relay::VENDOR_PATH,
            vendor.segment(),
            path.trim_start_matches('/')
        );
        self.url(&path, query)
    }

    /// The WebSocket URL of `path` on `vendor`'s server.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::InvalidUrl`] if the combined URL cannot be parsed.
    pub fn vendor_ws_url(
        &self,
        vendor: DeviceHubVendor,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<Url, ClientError> {
        to_ws(self.vendor_http_url(vendor, path, query)?)
    }

    /// The WebSocket URL of the typed requests.
    fn typed_url(&self) -> Result<Url, ClientError> {
        to_ws(self.url(device_relay::PATH, &[])?)
    }

    /// Opens the one WebSocket at `url`.
    async fn websocket(self, url: Url) -> Result<WebSocket, DeviceHubError> {
        use tokio_tungstenite::tungstenite::{Error, client::IntoClientRequest as _};
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|err| DeviceHubError::Network(err.to_string()))?;
        request.headers_mut().extend(self.headers());
        match tokio_tungstenite::connect_async(request).await {
            Ok((socket, _)) => Ok(socket),
            Err(Error::Http(answer)) => Err(DeviceHubError::of_status(answer.status().as_u16())
                .unwrap_or(DeviceHubError::HttpStatus(answer.status().as_u16()))),
            Err(err) => Err(DeviceHubError::Network(err.to_string())),
        }
    }

    /// Percent-encodes one URL path segment.
    #[must_use]
    pub fn encode_path_segment(segment: &str) -> String {
        let mut out = String::with_capacity(segment.len());
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                out.push(char::from(byte));
            } else {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
        out
    }
}

type WebSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn to_ws(mut url: Url) -> Result<Url, ClientError> {
    url.set_scheme("ws")
        .map_err(|()| ClientError::Connection("unsupported device relay address".to_owned()))?;
    Ok(url)
}

/// The HTTP client the calls here take.
pub type HttpClient = reqwest::Client;

/// An HTTP client for relays: a token goes to the address the Hub named and nowhere else, so it follows no redirect and
/// uses no proxy.
///
/// # Errors
///
/// Returns [`ClientError::Connection`] when the client cannot be built.
pub fn relay_http_client() -> Result<HttpClient, ClientError> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|err| ClientError::Connection(err.to_string()))
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Access to a relay at `address` with a synthetic token.
    pub(crate) fn access(address: std::net::SocketAddr, token: &str) -> DeviceHubAccess {
        let relay = Url::parse(&format!("http://{address}")).expect("relay URL");
        DeviceHubAccess::new(relay, token.to_owned()).expect("device access")
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::test_support::access;
    use super::*;

    fn sample() -> DeviceHubAccess {
        access(([10, 44, 0, 9], 3790).into(), "synthetic-device-token")
    }

    #[test]
    fn devices_urls_keep_the_vendor_paths_and_never_carry_the_token() {
        let access = sample();
        let mjpeg = access
            .vendor_http_url(
                DeviceHubVendor::ServeSim,
                &format!(
                    "/helper/{}/stream.mjpeg",
                    DeviceHubAccess::encode_path_segment("device id/1")
                ),
                &[],
            )
            .unwrap();
        assert_eq!(
            mjpeg.as_str(),
            "http://10.44.0.9:3790/api/device-hub/vendor/serve-sim/helper/device%20id%2F1/stream.mjpeg"
        );
        let input = access
            .vendor_ws_url(
                DeviceHubVendor::ServeEmu,
                "/ws",
                &[("device", "emulator-5554"), ("frame-meta", "1")],
            )
            .unwrap();
        assert_eq!(
            input.as_str(),
            "ws://10.44.0.9:3790/api/device-hub/vendor/serve-emu/ws?device=emulator-5554&frame-meta=1"
        );
        assert_eq!(
            access.typed_url().unwrap().as_str(),
            "ws://10.44.0.9:3790/v1/devices"
        );
    }

    #[test]
    fn devices_access_never_prints_its_token() {
        let access = sample();
        let headers = access.headers();
        assert_eq!(headers[AUTHORIZATION], "Bearer synthetic-device-token");
        for text in [format!("{access:?}"), format!("{headers:?}")] {
            assert!(!text.contains("synthetic-device-token"), "{text}");
        }
    }

    #[test]
    fn devices_access_refuses_another_scheme_and_an_unusable_token() {
        for (relay, token) in [
            ("https://10.44.0.9:3790", "synthetic"),
            ("ws://10.44.0.9:3790", "synthetic"),
            ("http://10.44.0.9:3790", " "),
            ("http://10.44.0.9:3790", "synthetic\r\nx: y"),
        ] {
            let error = DeviceHubAccess::new(Url::parse(relay).unwrap(), token.to_owned())
                .expect_err("refused");
            assert!(!error.to_string().contains("synthetic"), "{error}");
        }
    }

    #[test]
    fn devices_errors_retry_only_what_a_fresh_token_can_mend() {
        for error in [
            DeviceHubError::Unauthorized,
            DeviceHubError::HttpStatus(502),
            DeviceHubError::HttpStatus(503),
            DeviceHubError::Network("reset".into()),
            DeviceHubError::Refused(RelayError::PlatformUnavailable),
        ] {
            assert!(error.is_retryable(), "{error:?}");
        }
        for error in [
            DeviceHubError::Forbidden,
            DeviceHubError::HttpStatus(404),
            DeviceHubError::TransportLocked,
            DeviceHubError::Refused(RelayError::ScopeRequired),
            DeviceHubError::Refused(RelayError::DeviceStopped),
        ] {
            assert!(!error.is_retryable(), "{error:?}");
        }
    }

    /// The token must stop at the address the Hub named.
    #[tokio::test]
    async fn devices_requests_follow_no_redirect() {
        let elsewhere = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = relay.local_addr().unwrap();
        let location = elsewhere.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = relay.accept().await.unwrap();
            let mut request = [0; 2048];
            let _ = socket.read(&mut request).await;
            let answer = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: http://{location}/\r\ncontent-length: 0\r\n\r\n"
            );
            let _ = socket.write_all(answer.as_bytes()).await;
        });
        let error = capture_device_screenshot(
            &relay_http_client().unwrap(),
            access(address, "synthetic"),
            DevicePlatform::Ios,
            "UDID-1",
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, DeviceHubError::HttpStatus(307)),
            "{error:?}"
        );
        assert!(
            futures::FutureExt::now_or_never(elsewhere.accept()).is_none(),
            "nothing reached the other address"
        );
    }
}
