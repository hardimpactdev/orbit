//! The typed connection: one WebSocket that carries [`device_relay`](orbit_proto::device_relay) requests in order.
//!
//! A session is this connection's own name for one device. It holds nothing on the Mac, so another connection's session
//! ID means nothing here and all of them are gone when the connection ends.
use std::{collections::HashMap, time::Duration};

use futures::{SinkExt as _, StreamExt as _};
use hyper::{Request, Response, body::Incoming, header::HeaderValue};
use hyper_util::rt::TokioIo;
use orbit_proto::device_relay::{
    Action, Button, Device, DevicePlatform, DeviceScope, RelayError, Reply, Request as Operation,
};
use serde_json::json;
use tokio::time::MissedTickBehavior;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Error as SocketError, Message,
        handshake::derive_accept_key,
        protocol::{Role, WebSocketConfig},
    },
};

use super::{
    Admitted, Body, INVALID, Refused, handshake, switching,
    tools::{Command, Driver, Engine, Listed, is_virtual},
};

/// One request with its text. The Linux door takes 64 KiB from an Instance.
const MAX_FRAME: usize = 128 * 1024;
const MAX_SESSIONS: usize = 8;
/// Opening a session can boot the device and prepare the driver. The Linux door waits five minutes.
const OPEN_TIMEOUT: Duration = Duration::from_secs(290);
/// A client that answers no ping until the next one is gone.
const PING: Duration = Duration::from_secs(30);

struct Session {
    device: String,
    platform: DevicePlatform,
    /// Pixels of a screenshot per unit of the driver's coordinates.
    scale: f64,
}

struct Connection {
    admitted: Admitted,
    engine: Engine,
    sessions: HashMap<String, Session>,
}

impl Admitted {
    pub(super) fn open_typed(
        self,
        mut request: Request<Incoming>,
    ) -> Result<Response<Body>, Refused> {
        let key = handshake(request.method(), request.headers())?;
        let accept =
            HeaderValue::from_str(&derive_accept_key(key.as_bytes())).map_err(|_| INVALID)?;
        let client = hyper::upgrade::on(&mut request);
        tokio::spawn(async move {
            let cut = self.cut.clone();
            let connection = Connection {
                engine: Engine(self.permit.endpoints.engine),
                admitted: self,
                sessions: HashMap::new(),
            };
            let serve = async {
                let Ok(client) = client.await else { return };
                let config = WebSocketConfig::default()
                    .max_message_size(Some(MAX_FRAME))
                    .max_frame_size(Some(MAX_FRAME));
                let socket = WebSocketStream::from_raw_socket(
                    TokioIo::new(client),
                    Role::Server,
                    Some(config),
                )
                .await;
                // How the client left does not matter: its sessions go with it.
                let _ = connection.serve(socket).await;
            };
            tokio::select! {
                () = cut.cancelled() => {}
                () = serve => {}
            }
        });
        Ok(switching(accept))
    }
}

impl Connection {
    async fn serve(
        mut self,
        mut socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    ) -> Result<(), SocketError> {
        let mut ping = tokio::time::interval(PING);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await;
        let mut heard = true;
        loop {
            let message = tokio::select! {
                message = socket.next() => message,
                _ = ping.tick() => {
                    if !std::mem::take(&mut heard) {
                        return Ok(());
                    }
                    socket.send(Message::Ping(Vec::new().into())).await?;
                    continue;
                }
            };
            heard = true;
            let reply = match message.transpose()? {
                None | Some(Message::Close(_)) => return Ok(()),
                Some(Message::Text(text)) => match serde_json::from_str(text.as_str()) {
                    Ok(request) => self.answer(request).await,
                    Err(_) => Err(RelayError::Invalid),
                },
                Some(Message::Binary(_)) => Err(RelayError::Invalid),
                Some(_) => continue,
            };
            let reply = reply.unwrap_or_else(|error| Reply::Error { error });
            let text = serde_json::to_string(&reply)
                .map_err(|err| SocketError::Io(std::io::Error::other(err)))?;
            socket.send(Message::text(text)).await?;
        }
    }

    async fn answer(&mut self, request: Operation) -> Result<Reply, RelayError> {
        if !request.allowed_for(self.admitted.permit.scope) {
            return Err(RelayError::ScopeRequired);
        }
        match request {
            Operation::Inventory {} => {
                let mut devices = self.engine.list().await?;
                devices.retain(|device| self.admitted.relay.ready(device.platform));
                let devices = devices
                    .into_iter()
                    .map(|device| Device {
                        id: device.id,
                        name: device.name,
                        platform: device.platform,
                        running: device.booted,
                    })
                    .collect();
                Ok(Reply::Inventory { devices })
            }
            Operation::Session { device_id, start } => {
                if self.sessions.len() >= MAX_SESSIONS {
                    return Err(RelayError::Failed);
                }
                tokio::time::timeout(OPEN_TIMEOUT, self.open(&device_id, start))
                    .await
                    .map_err(|_| RelayError::Failed)?
            }
            Operation::Action { session_id, action } => {
                let session = self.session(&session_id)?;
                self.act(session, action).await?;
                Ok(Reply::Done {})
            }
            Operation::Screenshot { session_id } => {
                let session = self.session(&session_id)?;
                self.platform(session.platform)?;
                let screen = self
                    .engine
                    .screenshot(session.platform, &session.device)
                    .await?;
                Ok(Reply::Screenshot {
                    png: screen.base64(),
                })
            }
            Operation::Close { session_id } => {
                self.sessions
                    .remove(&session_id)
                    .ok_or(RelayError::SessionNotFound)?;
                Ok(Reply::Done {})
            }
        }
    }

    fn session(&self, id: &str) -> Result<&Session, RelayError> {
        self.sessions.get(id).ok_or(RelayError::SessionNotFound)
    }

    fn platform(&self, platform: DevicePlatform) -> Result<(), RelayError> {
        let ready = self.admitted.relay.ready(platform);
        ready.then_some(()).ok_or(RelayError::PlatformUnavailable)
    }

    async fn open(&mut self, device_id: &str, start: bool) -> Result<Reply, RelayError> {
        let listed: Listed = self
            .engine
            .list()
            .await?
            .into_iter()
            .find(|device| device.id == device_id)
            .ok_or(RelayError::DeviceNotFound)?;
        let platform = listed.platform;
        self.platform(platform)?;
        let device = match (listed.booted, start) {
            (true, _) => listed.id,
            (false, true) => self.engine.boot(&listed).await?,
            (false, false) => return Err(RelayError::DeviceStopped),
        };
        if !is_virtual(platform, &device) {
            return Err(RelayError::Failed);
        }
        let mut scale = 1.0;
        if platform == DevicePlatform::Ios {
            self.engine.attach(&device).await?;
            if self.admitted.permit.scope != DeviceScope::Read {
                let (devices, udid) = (self.admitted.relay.devices.clone(), device.clone());
                scale = tokio::task::spawn_blocking(move || devices.host.ios_scale(&udid))
                    .await
                    .ok()
                    .flatten()
                    .ok_or(RelayError::Failed)?;
                // Builds and starts the driver's test runner now. The first action could not wait that long.
                let prepare = Command {
                    name: "prepare",
                    positionals: vec!["ios-runner".into()],
                    ..Command::default()
                };
                self.drive(platform, &device, None, vec![prepare]).await?;
            }
        }
        let screen = self.engine.screenshot(platform, &device).await?;
        let session_id = uuid::Uuid::new_v4().simple().to_string();
        let session = Session {
            device,
            platform,
            scale,
        };
        self.sessions.insert(session_id.clone(), session);
        Ok(Reply::Session {
            session_id,
            width: screen.width,
            height: screen.height,
        })
    }

    async fn act(&self, session: &Session, action: Action) -> Result<(), RelayError> {
        self.platform(session.platform)?;
        let (app, commands) = plan(session, action)?;
        self.drive(session.platform, &session.device, app, commands)
            .await
    }

    /// Runs `commands` once the device's earlier ones are done. Apart from this connection's task, so that a connection
    /// that is cut stops them and still closes the driver's session.
    async fn drive(
        &self,
        platform: DevicePlatform,
        device: &str,
        app: Option<String>,
        commands: Vec<Command>,
    ) -> Result<(), RelayError> {
        let line = self.admitted.relay.line(device);
        let driver = Driver::new(&self.admitted.permit.endpoints);
        let (cut, device) = (self.admitted.cut.clone(), device.to_owned());
        tokio::spawn(async move {
            let _turn = tokio::select! {
                biased;
                () = cut.cancelled() => return Err(RelayError::Failed),
                turn = line.lock_owned() => turn,
            };
            driver.run(platform, &device, app, commands, &cut).await
        })
        .await
        .map_err(|_| RelayError::Failed)?
    }
}

/// What the driver does for `action`: the app it opens first, if any, and its commands after that.
fn plan(session: &Session, action: Action) -> Result<(Option<String>, Vec<Command>), RelayError> {
    let at = |pixel: u32| f64::from(pixel) / session.scale;
    let command = |name, positionals: Vec<String>| Command {
        name,
        positionals,
        ..Command::default()
    };
    let commands = match action {
        Action::Tap { x, y } => {
            vec![command("press", vec![at(x).to_string(), at(y).to_string()])]
        }
        Action::Swipe {
            from_x,
            from_y,
            to_x,
            to_y,
            duration_ms,
        } => vec![Command {
            input: Some(json!({
                "kind": "pan",
                "origin": {"x": at(from_x), "y": at(from_y)},
                "delta": {"x": at(to_x) - at(from_x), "y": at(to_y) - at(from_y)},
                "durationMs": duration_ms,
            })),
            ..command("gesture", Vec::new())
        }],
        Action::Text { text } => {
            // The driver takes a first word like `@e1` for one of its element names, so leading `@`s go in alone.
            let rest = text.trim_start_matches('@');
            let (at_signs, rest) = text.split_at(text.len() - rest.len());
            [at_signs, rest]
                .into_iter()
                .filter(|part| !part.is_empty())
                .map(|part| command("type", vec![part.to_owned()]))
                .collect()
        }
        Action::Button { button } => vec![match (button, session.platform) {
            (Button::Home, _) => command("home", Vec::new()),
            (Button::Back, DevicePlatform::Android) => Command {
                flags: vec![("backMode", "system")],
                ..command("back", Vec::new())
            },
            (Button::Lock, DevicePlatform::Android) => {
                command("hardware-button", vec!["power".into()])
            }
            // Neither exists there: an iPhone has no Back, and no command of the two tools locks an iOS Simulator.
            (Button::Back | Button::Lock, DevicePlatform::Ios) => return Err(RelayError::Failed),
        }],
        Action::Launch { app_id } => {
            // The driver would also open a URL, a path or an app by its name.
            if !is_app_id(&app_id) {
                return Err(RelayError::Invalid);
            }
            return Ok((Some(app_id), Vec::new()));
        }
    };
    Ok((None, commands))
}

/// Whether `id` is a bundle ID or package name: dotted words, and nothing a URL or a path needs.
fn is_app_id(id: &str) -> bool {
    id.len() <= 255
        && id.contains('.')
        && id.split('.').all(|word| {
            word.starts_with(|c: char| c.is_ascii_alphanumeric())
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
}
