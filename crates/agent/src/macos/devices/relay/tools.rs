//! Loopback clients of the two device tools, with the few calls the typed operations make.
//!
//! The engine lists, boots and shows devices. The driver controls them. An error is only ever [`RelayError::Failed`]
//! here: what a tool says can quote what was typed.
use std::{net::SocketAddrV4, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{SinkExt as _, StreamExt as _};
use http_body_util::{BodyExt as _, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Bytes, Incoming},
    header::{self, HeaderValue},
};
use hyper_util::rt::TokioIo;
use orbit_proto::device_relay::{DevicePlatform, RelayError};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use super::{super::Endpoints, BoxError};

/// Lets the engine's own 30 seconds for `simctl` end first.
const LIST_TIMEOUT: Duration = Duration::from_secs(40);
const BOOT_TIMEOUT: Duration = Duration::from_secs(180);
const SCREENSHOT_TIMEOUT: Duration = Duration::from_secs(20);
const PRESS_TIMEOUT: Duration = Duration::from_secs(10);
/// The first command on an iOS runtime builds and starts the driver's test runner.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(240);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(15);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a device may take to stop once the engine was told, and how often to look.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_CHECK: Duration = Duration::from_secs(1);
const MAX_JSON: usize = 4 * 1024 * 1024;
const MAX_IMAGE: usize = 20 * 1024 * 1024;

/// Whether `device` is how the engine names an iOS Simulator or a running Android emulator. A phone on a cable has
/// another form.
pub(super) fn is_virtual(platform: DevicePlatform, device: &str) -> bool {
    match platform {
        DevicePlatform::Ios => uuid::Uuid::try_parse(device).is_ok_and(|_| device.len() == 36),
        DevicePlatform::Android => device
            .strip_prefix("emulator-")
            .is_some_and(|port| port.parse::<u16>().is_ok() && !port.starts_with('+')),
    }
}

/// Sends one request on a connection of its own, which lasts until its answer is read or dropped.
pub(super) async fn send<B>(
    to: SocketAddrV4,
    request: Request<B>,
) -> Result<Response<Incoming>, BoxError>
where
    B: Body + Send + 'static,
    B::Data: Send,
    B::Error: Into<BoxError>,
{
    let stream = TcpStream::connect(to).await?;
    stream.set_nodelay(true)?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection.with_upgrades());
    Ok(sender.send_request(request).await?)
}

async fn fetch(
    to: SocketAddrV4,
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
    limit: (Duration, usize),
) -> Result<(StatusCode, Bytes), RelayError> {
    let exchange = async {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, to.to_string());
        if let Some(bearer) = bearer {
            let mut value = HeaderValue::from_str(&format!("Bearer {bearer}"))?;
            value.set_sensitive(true);
            request = request.header(header::AUTHORIZATION, value);
        }
        if body.is_some() {
            request = request.header(header::CONTENT_TYPE, "application/json");
        }
        let body = body.map(Value::to_string).unwrap_or_default();
        let answer = send(to, request.body(Full::new(Bytes::from(body)))?).await?;
        let status = answer.status();
        let body = Limited::new(answer.into_body(), limit.1).collect().await?;
        Ok::<_, BoxError>((status, body.to_bytes()))
    };
    tokio::time::timeout(limit.0, exchange)
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(RelayError::Failed)
}

/// A device as the engine lists it.
#[derive(Debug, Deserialize)]
pub(super) struct Listed {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) platform: DevicePlatform,
    pub(super) booted: bool,
    physical: bool,
}

#[derive(Deserialize)]
struct Listing {
    simulators: Vec<Listed>,
    emulators: Vec<Listed>,
}

#[derive(Deserialize)]
struct Outcome {
    ok: bool,
    /// The emulator a boot started. Until then an Android device goes by its name.
    serial: Option<String>,
}

pub(super) struct Engine(pub(super) SocketAddrV4);

impl Engine {
    async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<T, RelayError> {
        let (status, body) = fetch(self.0, method, path, None, body, (timeout, MAX_JSON)).await?;
        serde_json::from_slice(&body)
            .ok()
            .filter(|_| status.is_success())
            .ok_or(RelayError::Failed)
    }

    /// Every simulator and emulator. Phones on a cable are not this relay's.
    pub(super) async fn list(&self) -> Result<Vec<Listed>, RelayError> {
        let Listing {
            mut simulators,
            emulators,
        } = self
            .json(Method::GET, "/api/devices", None, LIST_TIMEOUT)
            .await?;
        simulators.extend(emulators);
        simulators.retain(|device| !device.physical);
        Ok(simulators)
    }

    /// Boots a listed device and answers the ID it runs under.
    pub(super) async fn boot(&self, device: &Listed) -> Result<String, RelayError> {
        let body = json!({"platform": device.platform, "id": device.id, "name": device.name});
        let booted: Outcome = self
            .json(Method::POST, "/api/devices/boot", Some(&body), BOOT_TIMEOUT)
            .await?;
        booted
            .ok
            .then(|| booted.serial.unwrap_or_else(|| device.id.clone()))
            .ok_or(RelayError::Failed)
    }

    /// Powers a running device off and answers once the engine no longer lists it as running.
    ///
    /// The engine refuses a simulator that is already off, so what it lists afterwards decides, not its answer.
    pub(super) async fn shutdown(
        &self,
        platform: DevicePlatform,
        device: &str,
    ) -> Result<(), RelayError> {
        let (path, body) = match platform {
            // Ends the engine's capture of the simulator first.
            DevicePlatform::Ios => (
                "/vendor/serve-sim/grid/api/shutdown",
                json!({"udid": device}),
            ),
            DevicePlatform::Android => (
                "/api/devices/shutdown",
                json!({"platform": platform, "id": device}),
            ),
        };
        let told: Result<Outcome, RelayError> = self
            .json(Method::POST, path, Some(&body), SHUTDOWN_TIMEOUT)
            .await;
        let told = told.is_ok_and(|outcome| outcome.ok);
        let stopped = async {
            loop {
                let runs = self.list().await?.into_iter().any(|listed| {
                    listed.platform == platform && listed.booted && listed.id == device
                });
                match (runs, told) {
                    (false, _) => return Ok(()),
                    (true, false) => return Err(RelayError::Failed),
                    (true, true) => tokio::time::sleep(STOP_CHECK).await,
                }
            }
        };
        tokio::time::timeout(STOP_TIMEOUT, stopped)
            .await
            .map_err(|_| RelayError::Failed)?
    }

    /// Prepares a running simulator's streams. An emulator's need nothing.
    pub(super) async fn attach(&self, udid: &str) -> Result<(), RelayError> {
        let path = "/vendor/serve-sim/grid/api/start";
        let body = json!({"udid": udid});
        let attached: Outcome = self
            .json(Method::POST, path, Some(&body), BOOT_TIMEOUT)
            .await?;
        attached.ok.then_some(()).ok_or(RelayError::Failed)
    }

    pub(super) async fn screenshot(
        &self,
        platform: DevicePlatform,
        device: &str,
    ) -> Result<Screen, RelayError> {
        let vendor = match platform {
            DevicePlatform::Ios => "serve-sim",
            DevicePlatform::Android => "serve-emu",
        };
        let path = format!("/vendor/{vendor}/api/screenshot?device={device}");
        let limit = (SCREENSHOT_TIMEOUT, MAX_IMAGE);
        let (status, png) = fetch(self.0, Method::POST, &path, None, None, limit).await?;
        status
            .is_success()
            .then_some(png)
            .and_then(Screen::of)
            .ok_or(RelayError::Failed)
    }
}

impl Engine {
    /// Presses a hardware button of the simulator `udid` through the engine's input socket, as Conn's own clients do.
    /// Returns once the engine has read the press. It does not say what the simulator made of it.
    pub(super) async fn press(&self, udid: &str, button: &'static str) -> Result<(), RelayError> {
        /// The engine's packets: a button, and that it takes input now.
        const BUTTON: u8 = 0x04;
        const ADMITTED: u8 = 0x83;
        let press = async {
            let url = format!("ws://{}/vendor/serve-sim/helper/ws?device={udid}", self.0);
            let stream = TcpStream::connect(self.0).await?;
            let (mut socket, _) = tokio_tungstenite::client_async(url, stream).await?;
            let ended = || BoxError::from("the simulator takes no input");
            loop {
                match socket.next().await.ok_or_else(ended)?? {
                    Message::Binary(packet) if packet.first() == Some(&ADMITTED) => break,
                    _ => {}
                }
            }
            let mut packet = vec![BUTTON];
            packet.extend(json!({"button": button}).to_string().bytes());
            socket.send(Message::binary(packet)).await?;
            // The engine reads its frames in order, so its pong follows the press.
            socket.send(Message::Ping(Bytes::new())).await?;
            while !matches!(socket.next().await.ok_or_else(ended)??, Message::Pong(_)) {}
            socket.close(None).await?;
            Ok::<_, BoxError>(())
        };
        tokio::time::timeout(PRESS_TIMEOUT, press)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or(RelayError::Failed)
    }
}

/// A PNG of a device's screen.
pub(super) struct Screen {
    png: Bytes,
    pub(super) width: u32,
    pub(super) height: u32,
}

impl Screen {
    fn of(png: Bytes) -> Option<Self> {
        let head = png.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
        // The first chunk's length and type, then the size.
        let size = head
            .get(4..16)
            .and_then(|chunk| chunk.strip_prefix(b"IHDR"))?;
        let side = |at: usize| Some(u32::from_be_bytes(size.get(at..at + 4)?.try_into().ok()?));
        let (width, height) = (side(0)?, side(4)?);
        (width > 0 && height > 0).then_some(Self { png, width, height })
    }

    pub(super) fn base64(&self) -> String {
        STANDARD.encode(&self.png)
    }
}

/// One of the driver's commands: only [`super::typed`] writes them.
#[derive(Debug, Default)]
pub(super) struct Command {
    pub(super) name: &'static str,
    pub(super) positionals: Vec<String>,
    pub(super) input: Option<Value>,
    pub(super) flags: Vec<(&'static str, &'static str)>,
}

pub(super) struct Driver {
    address: SocketAddrV4,
    token: Zeroizing<String>,
}

impl Driver {
    pub(super) fn new(endpoints: &Endpoints) -> Self {
        Self {
            address: endpoints.driver,
            token: endpoints.driver_token.clone(),
        }
    }

    /// Runs `commands` on `device` in a driver session of their own.
    ///
    /// The driver gives a session its device until it is closed, so none stays open between two actions: a person and an
    /// agent can use one device in turn, and a connection that ends leaves nothing behind. The session is named after the
    /// device, so what an Agent that stopped midway left is closed first.
    pub(super) async fn run(
        &self,
        platform: DevicePlatform,
        device: &str,
        app: Option<String>,
        commands: Vec<Command>,
        cut: &CancellationToken,
    ) -> Result<(), RelayError> {
        self.close(device).await;
        let work = async {
            let open = Command {
                name: "open",
                positionals: app.into_iter().collect(),
                ..Command::default()
            };
            for command in std::iter::once(open).chain(commands) {
                self.call(platform, device, &command, COMMAND_TIMEOUT)
                    .await?;
            }
            Ok(())
        };
        let done = tokio::select! {
            biased;
            () = cut.cancelled() => Err(RelayError::Failed),
            done = work => done,
        };
        self.close(device).await;
        done
    }

    async fn close(&self, device: &str) {
        let params =
            json!({"session": session(device), "command": "close", "positionals": [], "flags": {}});
        // Nothing is open most of the time, which the driver answers with an error.
        let _ = self.rpc(params, CLOSE_TIMEOUT).await;
    }

    async fn call(
        &self,
        platform: DevicePlatform,
        device: &str,
        command: &Command,
        timeout: Duration,
    ) -> Result<(), RelayError> {
        let selector = match platform {
            DevicePlatform::Ios => "udid",
            DevicePlatform::Android => "serial",
        };
        let mut params = json!({
            "session": session(device),
            "command": command.name,
            "positionals": command.positionals,
            "flags": {"platform": platform, selector: device},
        });
        if let Some(input) = &command.input {
            params["input"] = input.clone();
        }
        for (name, value) in &command.flags {
            params["flags"][name] = json!(value);
        }
        let answer = self.rpc(params, timeout).await?;
        if answer.pointer("/result/ok") == Some(&Value::Bool(true)) {
            return Ok(());
        }
        let code = answer.pointer("/error/data/code").and_then(Value::as_str);
        tracing::warn!(
            command = command.name,
            code = code.unwrap_or("unknown"),
            "the device driver refused a command"
        );
        Err(RelayError::Failed)
    }

    async fn rpc(&self, params: Value, timeout: Duration) -> Result<Value, RelayError> {
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": "agent_device.command", "params": params});
        let limit = (timeout, MAX_JSON);
        let bearer = Some(self.token.as_str());
        let (_, answer) = fetch(
            self.address,
            Method::POST,
            "/rpc",
            bearer,
            Some(&body),
            limit,
        )
        .await?;
        serde_json::from_slice(&answer).map_err(|_| RelayError::Failed)
    }
}

fn session(device: &str) -> String {
    format!("orbit-{device}")
}
