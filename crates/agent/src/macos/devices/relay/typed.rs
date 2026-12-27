//! The typed connection: one WebSocket that carries [`device_relay`](orbit_proto::device_relay) requests in order.
//!
//! A session is this connection's own name for one device. It holds nothing on the Mac, so another connection's session
//! ID means nothing here and all of them are gone when the connection ends.
use std::{
    collections::{HashMap, VecDeque},
    time::Duration,
};

use futures::{SinkExt as _, StreamExt as _};
use hyper::{Request, Response, body::Incoming, header::HeaderValue};
use hyper_util::rt::TokioIo;
use orbit_proto::device_relay::{
    Action, Button, Device, DevicePlatform, DeviceScope, RelayError, Reply, Request as Operation,
};
use serde_json::json;
use tokio::time::{Interval, MissedTickBehavior};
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
    tools::{Command, Driver, Engine, Listed, Screen, is_virtual},
};

/// One request with its text. The Linux door takes 64 KiB from an Instance.
const MAX_FRAME: usize = 128 * 1024;
const MAX_SESSIONS: usize = 8;
/// How many requests a client may send ahead of their replies.
const MAX_WAITING: usize = 16;
/// Opening a session can boot the device and prepare the driver. The Linux door waits five minutes.
const OPEN_TIMEOUT: Duration = Duration::from_secs(290);
/// A client that answers no ping until the next one is gone.
const PING: Duration = Duration::from_secs(30);

struct Session {
    target: Target,
    /// Pixels of a screenshot per unit of the driver's coordinates.
    scale: f64,
}

/// The device a session selected.
#[derive(Clone)]
struct Target {
    platform: DevicePlatform,
    /// How the tools name it while it runs.
    device: String,
    /// The virtual device an Android serial stood for. The serial is only a port, and the next emulator can get it. An
    /// iOS Simulator's UDID is its own.
    avd: Option<String>,
}

impl Target {
    /// The running `device` the engine lists as `name`.
    fn of(platform: DevicePlatform, device: String, name: String) -> Result<Self, RelayError> {
        // An emulator whose name the engine could not read goes by its serial, which identifies nothing.
        let avd = (platform == DevicePlatform::Android).then_some(name);
        if !is_virtual(platform, &device) || avd.as_ref() == Some(&device) {
            return Err(RelayError::Failed);
        }
        Ok(Self {
            platform,
            device,
            avd,
        })
    }

    /// Refuses once another virtual device runs under the selected one's serial, or none does.
    async fn verify(&self, engine: &Engine) -> Result<(), RelayError> {
        let Some(avd) = &self.avd else { return Ok(()) };
        let same = |listed: &Listed| {
            listed.platform == self.platform
                && listed.booted
                && listed.id == self.device
                && listed.name == *avd
        };
        let devices = engine.list().await?;
        let runs = devices.iter().any(same);
        runs.then_some(()).ok_or(RelayError::DeviceStopped)
    }

    /// The screen of the selected device. Checked before the capture, so that it never touches another device, and again
    /// after it, for one that was replaced meanwhile.
    async fn screen(&self, engine: &Engine) -> Result<Screen, RelayError> {
        self.verify(engine).await?;
        let screen = engine.screenshot(self.platform, &self.device).await?;
        self.verify(engine).await?;
        Ok(screen)
    }
}

/// What an action takes.
enum Work {
    /// The driver opens `app`, if any, and then runs `commands`.
    Drive {
        app: Option<String>,
        commands: Vec<Command>,
    },
    /// The engine presses a simulator's hardware button.
    Press(&'static str),
    /// The engine powers the device off.
    Shutdown,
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
                let link = Link::new(
                    WebSocketStream::from_raw_socket(
                        TokioIo::new(client),
                        Role::Server,
                        Some(config),
                    )
                    .await,
                );
                // How the client left does not matter: its sessions go with it, and what they still wait for.
                let cut = connection.admitted.cut.clone();
                let _ = connection.serve(link).await;
                cut.cancel();
            };
            tokio::select! {
                () = cut.cancelled() => {}
                () = serve => {}
            }
        });
        Ok(switching(accept))
    }
}

/// The client's end of the connection.
struct Link {
    socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    ping: Interval,
    /// Whether anything came since the last ping.
    heard: bool,
    /// Requests that came before the reply to an earlier one.
    waiting: VecDeque<Message>,
}

impl Link {
    fn new(socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>) -> Self {
        let mut ping = tokio::time::interval(PING);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.reset();
        Self {
            socket,
            ping,
            heard: true,
            waiting: VecDeque::new(),
        }
    }

    /// The client's next request, or nothing once the client left or went silent.
    async fn hear(&mut self) -> Option<Message> {
        loop {
            tokio::select! {
                message = self.socket.next() => {
                    self.heard = true;
                    match message?.ok()? {
                        Message::Close(_) => return None,
                        request @ (Message::Text(_) | Message::Binary(_)) => return Some(request),
                        _ => {}
                    }
                }
                _ = self.ping.tick() => {
                    if !std::mem::take(&mut self.heard) {
                        return None;
                    }
                    let ping = Message::Ping(Vec::new().into());
                    self.socket.send(ping).await.ok()?;
                }
            }
        }
    }

    /// Listens while a request is answered, and resolves only once the client left or sent too much ahead.
    async fn left(&mut self) {
        while self.waiting.len() < MAX_WAITING {
            match self.hear().await {
                Some(request) => self.waiting.push_back(request),
                None => return,
            }
        }
    }
}

impl Connection {
    /// Answers requests in order until the client leaves, also in the middle of one: the caller then cuts what it
    /// started, so nothing a client asked for runs after it left.
    async fn serve(mut self, mut link: Link) -> Result<(), SocketError> {
        loop {
            let request = match link.waiting.pop_front() {
                Some(request) => request,
                None => match link.hear().await {
                    Some(request) => request,
                    None => return Ok(()),
                },
            };
            let answer = async {
                let Message::Text(text) = request else {
                    return Err(RelayError::Invalid);
                };
                let request =
                    serde_json::from_str(text.as_str()).map_err(|_| RelayError::Invalid)?;
                self.answer(request).await
            };
            let reply = tokio::select! {
                biased;
                reply = answer => reply,
                () = link.left() => return Ok(()),
            };
            let reply = reply.unwrap_or_else(|error| Reply::Error { error });
            let text = serde_json::to_string(&reply)
                .map_err(|err| SocketError::Io(std::io::Error::other(err)))?;
            link.socket.send(Message::text(text)).await?;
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
                self.platform(session.target.platform)?;
                let screen = session.target.screen(&self.engine).await?;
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
            Operation::Shutdown { device_id, name } => {
                self.shutdown(&device_id, name).await?;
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

    /// Powers off the running simulator or emulator that has both `device_id` and `name`, after the inputs before it.
    async fn shutdown(&self, device_id: &str, name: String) -> Result<(), RelayError> {
        let listed = self.engine.list().await?;
        let listed = listed
            .into_iter()
            .find(|device| device.id == device_id && device.name == name)
            .ok_or(RelayError::DeviceNotFound)?;
        self.platform(listed.platform)?;
        if !listed.booted {
            return Err(RelayError::DeviceStopped);
        }
        let target = Target::of(listed.platform, listed.id, name)?;
        self.work(&target, Work::Shutdown).await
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
        let target = Target::of(platform, device, listed.name)?;
        let mut scale = 1.0;
        if platform == DevicePlatform::Ios {
            self.engine.attach(&target.device).await?;
            if self.admitted.permit.scope != DeviceScope::Read {
                let devices = self.admitted.relay.devices.clone();
                let udid = target.device.clone();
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
                let work = Work::Drive {
                    app: None,
                    commands: vec![prepare],
                };
                self.work(&target, work).await?;
            }
        }
        let screen = target.screen(&self.engine).await?;
        let session_id = uuid::Uuid::new_v4().simple().to_string();
        self.sessions
            .insert(session_id.clone(), Session { target, scale });
        Ok(Reply::Session {
            session_id,
            width: screen.width,
            height: screen.height,
        })
    }

    async fn act(&self, session: &Session, action: Action) -> Result<(), RelayError> {
        self.platform(session.target.platform)?;
        self.work(&session.target, plan(session, action)?).await
    }

    /// Does `work` once the device's earlier work is done, if it is still the same device then. Apart from this
    /// connection's task, so that a connection that is cut stops it and still closes the driver's session.
    async fn work(&self, target: &Target, work: Work) -> Result<(), RelayError> {
        let line = self.admitted.relay.line(&target.device);
        let endpoints = self.admitted.permit.endpoints.clone();
        let (cut, target) = (self.admitted.cut.clone(), target.clone());
        tokio::spawn(async move {
            let engine = Engine(endpoints.engine);
            let ready = async {
                let turn = line.lock_owned().await;
                target.verify(&engine).await.map(|()| turn)
            };
            let _turn = tokio::select! {
                biased;
                () = cut.cancelled() => return Err(RelayError::Failed),
                turn = ready => turn?,
            };
            match work {
                Work::Drive { app, commands } => {
                    Driver::new(&endpoints)
                        .run(target.platform, &target.device, app, commands, &cut)
                        .await
                }
                Work::Press(button) => tokio::select! {
                    biased;
                    () = cut.cancelled() => Err(RelayError::Failed),
                    pressed = engine.press(&target.device, button) => pressed,
                },
                // Told to stop, the device stops whether the client stays or not.
                Work::Shutdown => engine.shutdown(target.platform, &target.device).await,
            }
        })
        .await
        .map_err(|_| RelayError::Failed)?
    }
}

/// What does `action`.
fn plan(session: &Session, action: Action) -> Result<Work, RelayError> {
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
        Action::Button { button } => vec![match (button, session.target.platform) {
            (Button::Home, _) => command("home", Vec::new()),
            (Button::Back, DevicePlatform::Android) => Command {
                flags: vec![("backMode", "system")],
                ..command("back", Vec::new())
            },
            // Android's alone.
            (Button::Back, DevicePlatform::Ios) => return Err(RelayError::Failed),
            (Button::Lock, DevicePlatform::Android) => {
                command("hardware-button", vec!["power".into()])
            }
            // The driver has no such command for iOS.
            (Button::Lock, DevicePlatform::Ios) => return Ok(Work::Press("lock")),
        }],
        Action::Launch { app_id } => {
            // The driver would also open a URL, a path or an app by its name.
            if !is_app_id(&app_id) {
                return Err(RelayError::Invalid);
            }
            return Ok(Work::Drive {
                app: Some(app_id),
                commands: Vec::new(),
            });
        }
    };
    Ok(Work::Drive {
        app: None,
        commands,
    })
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
