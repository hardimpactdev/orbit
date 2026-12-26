//! The Macs agents use, through the Orbit-services door of this Instance's host
//! (`docs/concepts/instance-devices.mdx` at the repository root).
//!
//! The host asks the Hub for a fresh `agent` token before each operation, so the Hub's answer is
//! the permission. Nothing here remembers one: a refusal only ends the sessions the host ended
//! with it.
//!
//! A session belongs to one thread, Mac and device. Its command also belongs to the provider
//! session that opened it, and names nothing but a random ID, which grants nothing by itself: the
//! Mac, the device and the host's session ID stay here. These sessions are not in the Device panel's published state,
//! whose hosts installed clients could not decode.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use conn_hub_api::contract::device_relay::{Action, DevicePlatform, RelayError, Reply, Request};
use serde::Deserialize;
use serde_json::Value;

use crate::{
    errors::DeviceError,
    http, hub,
    model::{Availability, Device, HostStatus, Session},
};

/// What an agent's `hostId` starts with, before the Mac's Orbit name.
const HOST_PREFIX: &str = "node:";
const NODES_PATH: &str = "/api/v1/devices/nodes";
/// The door gives the Hub 15 s, a connection 10 s, a reply 60 s and a session 5 minutes.
const NODES_TIMEOUT: Duration = Duration::from_secs(20);
const REPLY_TIMEOUT: Duration = Duration::from_secs(100);
const OPEN_TIMEOUT: Duration = Duration::from_secs(330);
/// The first wait before a session nobody uses is closed again, and the longest.
const RELEASE_RETRY: Duration = Duration::from_secs(1);
const MAX_RELEASE_RETRY: Duration = Duration::from_mins(1);
/// The door ends a session without an operation after this long.
const IDLE: Duration = Duration::from_mins(30);

/// How this server reaches the Macs agents may use.
#[derive(Clone)]
pub struct MacAccess {
    /// The host's Orbit-services door: `http://<bridge>:<port>`.
    pub door: String,
    /// The Instance's own credential for the door. It never leaves this process.
    pub credential: String,
    /// This server's executable, which `device_open`'s command runs.
    pub program: PathBuf,
}

impl std::fmt::Debug for MacAccess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacAccess")
            .field("door", &self.door)
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

const CLOSED_MEANWHILE: &str = "The device was closed while device_open was preparing it, or the agent session ended. Call device_open again only if you still need it.";

/// Whom a command answers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOwner {
    pub thread_id: String,
    pub provider_session_id: String,
}

/// Why the door ran no operation. Its codes are matched here and its texts are never shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Denied {
    AgentsOff,
    Refused,
    SimulatorsOff,
    Offline,
    SessionLimit,
    Invalid,
    /// The Mac gave no usable answer. The operation may have run, and its session has ended.
    Lost,
    /// The door or the Hub gave no usable answer.
    Unavailable,
}

impl Denied {
    fn of(status: u16, body: &[u8]) -> Self {
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let code = body.pointer("/error/code").and_then(Value::as_str);
        match (status, code.unwrap_or_default()) {
            (_, "devices.agents_not_allowed") => Self::AgentsOff,
            (_, "devices.unavailable") => Self::SimulatorsOff,
            (_, "node.offline") => Self::Offline,
            (_, "devices.session_limit") => Self::SessionLimit,
            (_, "devices.request_invalid") => Self::Invalid,
            (_, "devices.relay_unavailable") => Self::Lost,
            (401 | 403, _) | (_, "node.unsupported_platform") => Self::Refused,
            _ => Self::Unavailable,
        }
    }

    /// Whether the door ended this Instance's sessions on the Mac with this answer.
    const fn ends_access(self) -> bool {
        matches!(
            self,
            Self::AgentsOff | Self::Refused | Self::SimulatorsOff | Self::Offline
        )
    }

    const fn status(self) -> &'static str {
        match self {
            Self::AgentsOff | Self::Refused => "refused",
            Self::Offline => "offline",
            _ => "failed",
        }
    }

    fn text(self, mac: &str) -> String {
        match self {
            Self::AgentsOff => format!(
                "Access denied: agents may not use devices on {mac}. Ask the user to turn on \"Allow agents to use devices\" for this Mac in Orbit."
            ),
            Self::Refused => format!(
                "Access denied: Orbit does not let this Instance use devices on {mac}. Ask the user to check this Instance's access to the Mac in Orbit."
            ),
            Self::SimulatorsOff => format!(
                "Simulators are off on {mac}. Ask the user to turn them on for this Mac in Orbit."
            ),
            Self::Offline => format!("{mac} is offline. Try again when it is online."),
            Self::SessionLimit => {
                "This Instance has too many open device sessions. Close one with device_close, or wait: a session ends after 30 minutes without use.".into()
            }
            Self::Invalid => format!("{mac} did not accept the request. Shorten or correct it."),
            Self::Lost => format!(
                "{mac} did not answer. The operation may have run on the device, and its session has ended. Call device_open again and look at the screen first."
            ),
            Self::Unavailable => format!(
                "Orbit gave no answer for {mac}. Try again shortly, but look at the screen before you repeat an input."
            ),
        }
    }
}

fn refusal(mac: &str, error: RelayError) -> DeviceError {
    DeviceError::tool(match error {
        RelayError::PlatformUnavailable => {
            format!("The device's platform is not ready on {mac}. Call device_list to see why.")
        }
        RelayError::DeviceNotFound => {
            format!("{mac} no longer has this device. Call device_list for current ids.")
        }
        RelayError::DeviceStopped => {
            format!("The device on {mac} is stopped. Call device_open again to start it.")
        }
        RelayError::SessionNotFound => {
            format!("The device session on {mac} has ended. Call device_open again.")
        }
        RelayError::Failed => format!(
            "The device on {mac} refused the operation or failed. Check it with device_screenshot."
        ),
        RelayError::Invalid | RelayError::ScopeRequired => {
            format!("{mac} did not accept the request.")
        }
    })
}

/// Why an operation on an open session failed.
enum Failure {
    Access(Denied),
    Device(RelayError),
}

impl Failure {
    fn on(self, mac: &str) -> DeviceError {
        match self {
            Self::Access(denied) => DeviceError::tool(denied.text(mac)),
            Self::Device(error) => refusal(mac, error),
        }
    }
}

/// A Mac whose devices this Instance's agents may use, as the Hub answered just now.
#[derive(Clone, Debug)]
pub(crate) struct Mac {
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) platforms: Vec<Availability>,
    pub(crate) status: HostStatus,
}

impl Mac {
    fn new(name: String, reported: &serde_json::Map<String, Value>) -> Self {
        let states: Vec<&str> = reported.values().filter_map(Value::as_str).collect();
        let platforms = reported
            .iter()
            .map(|(platform, state)| Availability {
                platform: platform.clone(),
                available: state == "ready",
                reason: match state.as_str().unwrap_or_default() {
                    "ready" => None,
                    "starting" => Some("It is starting. Try again shortly.".into()),
                    "xcode_missing" => Some("Xcode is not installed on this Mac.".into()),
                    "android_sdk_missing" => {
                        Some("The Android SDK is not installed on this Mac.".into())
                    }
                    "offline" => Some("This Mac is offline.".into()),
                    _ => Some("It is not ready on this Mac.".into()),
                },
            })
            .collect::<Vec<_>>();
        let status = if states.contains(&"ready") {
            HostStatus::new("ready", None)
        } else if states.is_empty() || states.contains(&"starting") {
            let detail = format!("{name} is starting its simulators. Try again shortly.");
            HostStatus::new("starting", Some(detail))
        } else if states.iter().all(|state| *state == "offline") {
            HostStatus::new("offline", Some(Denied::Offline.text(&name)))
        } else {
            let reasons: Vec<String> = platforms
                .iter()
                .filter_map(|p| Some(format!("{}: {}", p.platform, p.reason.as_ref()?)))
                .collect();
            HostStatus::new("failed", Some(reasons.join(" ")))
        };
        Self {
            id: format!("{HOST_PREFIX}{name}"),
            name,
            platforms,
            status,
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.status.status == "ready"
    }
}

/// One open session.
#[derive(Clone, Debug)]
pub(crate) struct MacSession {
    pub(crate) session: Session,
    pub(crate) device: Device,
    pub(crate) mac: String,
    /// The door's name for the session.
    id: String,
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// The ID of the session's command and its owner. `None` once the command ended, which can be
    /// before the session does.
    command: Option<(String, CommandOwner)>,
    used: Instant,
}

impl MacSession {
    pub(crate) fn command_id(&self) -> &str {
        self.command.as_ref().map_or("", |(id, _)| id)
    }

    fn close(&self) -> Request {
        Request::Close {
            session_id: self.id.clone(),
        }
    }
}

fn selects(
    session: &Session,
    thread_id: &str,
    host_id: Option<&str>,
    device_id: Option<&str>,
) -> bool {
    session.thread_id == thread_id
        && host_id.is_none_or(|id| session.host_id == id)
        && device_id.is_none_or(|id| session.device_id == id)
}

#[derive(Default)]
struct Table {
    open: Vec<MacSession>,
    /// Sessions nobody uses any more that still take a place on the host: a failed or replaced
    /// open. No tool sees them; [`Macs::release`] closes them.
    leaving: Vec<MacSession>,
    /// The `device_open` calls that run. A close, or the end of the agent session, takes the
    /// entry, and the call then closes what it opened.
    opening: Vec<Opening>,
    next: u64,
}

struct Opening {
    ticket: u64,
    owner: CommandOwner,
    /// What it opens, once that is known.
    session: Option<Session>,
}

/// A running `device_open`. It starts before the call first asks anyone, so nothing that ends
/// the thread or the agent session meanwhile is missed. Dropping it ends the entry.
pub(crate) struct Ticket {
    macs: Arc<Macs>,
    id: u64,
    owner: CommandOwner,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        crate::lock(&self.macs.table).take(self.id);
    }
}

impl Table {
    /// Ends the commands of the sessions that match, and returns those sessions.
    fn end_matching(
        &mut self,
        thread_id: &str,
        host_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Vec<MacSession> {
        self.open
            .iter_mut()
            .filter(|open| selects(&open.session, thread_id, host_id, device_id))
            .map(|open| {
                open.command = None;
                open.clone()
            })
            .collect()
    }

    /// Notes what `ticket` opens; `false` when its entry was taken.
    fn choose(&mut self, ticket: u64, session: &Session) -> bool {
        let opening = self.opening.iter_mut().find(|o| o.ticket == ticket);
        opening.is_some_and(|opening| opening.session.insert(session.clone()) == session)
    }

    /// Takes the entry of `ticket`; `false` when a close or the session's end took it before.
    fn take(&mut self, ticket: u64) -> bool {
        let before = self.opening.len();
        self.opening.retain(|opening| opening.ticket != ticket);
        self.opening.len() < before
    }
}

pub(crate) struct Macs {
    access: MacAccess,
    table: Mutex<Table>,
}

impl Macs {
    pub(crate) fn new(access: MacAccess) -> Self {
        Self {
            access,
            table: Mutex::default(),
        }
    }

    pub(crate) fn program(&self) -> &std::path::Path {
        &self.access.program
    }

    /// One exchange with the door. What went wrong on the way can name an address, so only that
    /// it did leaves here.
    async fn door(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<Vec<u8>, Denied> {
        let bearer = format!("Bearer {}", self.access.credential);
        let answer = http::fetch(
            method,
            &format!("{}{path}", self.access.door),
            &[("authorization", &bearer)],
            body,
            timeout,
            http::MAX_IMAGE_BYTES,
        )
        .await
        .map_err(|_| Denied::Unavailable)?;
        if answer.status == 200 {
            Ok(answer.body)
        } else {
            Err(Denied::of(answer.status, &answer.body))
        }
    }

    async fn ask(&self, mac: &str, request: &Request, timeout: Duration) -> Result<Reply, Denied> {
        let body = serde_json::to_value(request).map_err(|_| Denied::Invalid)?;
        let path = format!("{NODES_PATH}/{mac}");
        let answer = self.door("POST", &path, Some(&body), timeout).await?;
        serde_json::from_slice(&answer).map_err(|_| Denied::Lost)
    }

    /// The Macs the Hub lets this Instance's agents use now.
    pub(crate) async fn list(&self) -> Result<Vec<Mac>, DeviceError> {
        #[derive(Deserialize)]
        struct Node {
            name: String,
            #[serde(default)]
            platforms: serde_json::Map<String, Value>,
        }
        #[derive(Deserialize)]
        struct Nodes {
            nodes: Vec<Node>,
        }
        #[derive(Deserialize)]
        struct Answer {
            data: Nodes,
        }
        let answer = self
            .door("GET", NODES_PATH, None, NODES_TIMEOUT)
            .await
            .and_then(|body| {
                serde_json::from_slice::<Answer>(&body).map_err(|_| Denied::Unavailable)
            })
            .map_err(|denied| {
                DeviceError::tool(if denied == Denied::Refused {
                    "Access denied: Orbit does not let this Instance's agents use devices. Ask the user to check the Instance in Orbit."
                } else {
                    "Orbit could not list the Macs this Instance may use. Try again shortly."
                })
            })?;
        // A name goes into a path, so only what the door itself admits as one stays.
        let named = |node: &Node| {
            (1..=63).contains(&node.name.len())
                && node
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        };
        Ok(answer
            .data
            .nodes
            .into_iter()
            .filter(named)
            .map(|node| Mac::new(node.name, &node.platforms))
            .collect())
    }

    /// The devices of the ready `macs`, all asked at once. A Mac that does not answer says why in
    /// its status and does not hide the others.
    pub(crate) async fn devices(self: &Arc<Self>, macs: &mut [Mac]) -> Vec<Device> {
        let mut asking = tokio::task::JoinSet::new();
        for (index, mac) in macs.iter().enumerate().filter(|(_, mac)| mac.ready()) {
            let (this, name) = (self.clone(), mac.name.clone());
            asking.spawn(async move { (index, this.inventory(&name).await) });
        }
        let mut found = Vec::new();
        while let Some(answered) = asking.join_next().await {
            let Ok((index, answer)) = answered else {
                continue;
            };
            let Some(mac) = macs.get_mut(index) else {
                continue;
            };
            match answer {
                Ok(devices) => found.push((index, devices)),
                Err(denied) => {
                    mac.status = HostStatus::new(denied.status(), Some(denied.text(&mac.name)));
                }
            }
        }
        found.sort_by_key(|(index, _)| *index);
        found.into_iter().flat_map(|(_, devices)| devices).collect()
    }

    async fn inventory(&self, mac: &str) -> Result<Vec<Device>, Denied> {
        let reply = self.ask(mac, &Request::Inventory {}, REPLY_TIMEOUT).await;
        match reply {
            Ok(Reply::Inventory { devices }) => Ok(devices
                .into_iter()
                .map(|device| Device {
                    host_id: format!("{HOST_PREFIX}{mac}"),
                    id: device.id,
                    platform: match device.platform {
                        DevicePlatform::Ios => "ios".into(),
                        DevicePlatform::Android => "android".into(),
                    },
                    name: device.name,
                    version: String::new(),
                    booted: device.running,
                    physical: false,
                })
                .collect()),
            Ok(_) => Err(Denied::Unavailable),
            Err(denied) => {
                self.follow(mac, denied);
                Err(denied)
            }
        }
    }

    pub(crate) fn ticket(self: &Arc<Self>, owner: CommandOwner) -> Ticket {
        let mut table = crate::lock(&self.table);
        table.open.retain(|open| open.used.elapsed() < IDLE);
        table.next += 1;
        let id = table.next;
        table.opening.push(Opening {
            ticket: id,
            owner: owner.clone(),
            session: None,
        });
        Ticket {
            macs: self.clone(),
            id,
            owner,
        }
    }

    /// Opens `device` for the ticket's owner, replacing the thread's earlier session on it. It
    /// runs to its end when the caller stops waiting, so no session is left without a thread.
    pub(crate) async fn open(
        self: &Arc<Self>,
        ticket: Ticket,
        mac: &str,
        device: Device,
    ) -> Result<MacSession, DeviceError> {
        let session = Session {
            thread_id: ticket.owner.thread_id.clone(),
            host_id: device.host_id.clone(),
            device_id: device.id.clone(),
            platform: device.platform.clone(),
            opened_at: conn_support::time::now_iso(),
        };
        if !crate::lock(&self.table).choose(ticket.id, &session) {
            return Err(DeviceError::tool(CLOSED_MEANWHILE));
        }
        let (this, mac) = (self.clone(), mac.to_owned());
        tokio::spawn(async move { this.finish_open(ticket, session, mac, device).await })
            .await
            .unwrap_or_else(|_| Err(DeviceError::tool("Opening the device stopped.")))
    }

    async fn finish_open(
        self: &Arc<Self>,
        ticket: Ticket,
        session: Session,
        mac: String,
        device: Device,
    ) -> Result<MacSession, DeviceError> {
        let request = Request::Session {
            device_id: device.id.clone(),
            start: true,
        };
        let (id, width, height) = match self.ask(&mac, &request, OPEN_TIMEOUT).await {
            Ok(Reply::Session {
                session_id,
                width,
                height,
            }) => (session_id, width, height),
            Ok(Reply::Error { error }) => return Err(refusal(&mac, error)),
            Ok(_) => return Err(DeviceError::tool(Denied::Unavailable.text(&mac))),
            Err(denied) => {
                self.follow(&mac, denied);
                return Err(DeviceError::tool(denied.text(&mac)));
            }
        };
        let started = !device.booted;
        let mut opened = MacSession {
            session,
            device: Device {
                booted: true,
                ..device
            },
            mac,
            id,
            width,
            height,
            command: None,
            used: Instant::now(),
        };
        // Without its current ID a later open or close would miss this session.
        let identified = if started && opened.device.platform == "android" {
            self.identify(&mut opened).await
        } else {
            Ok(())
        };
        let (result, leaving) = {
            let mut table = crate::lock(&self.table);
            let wanted = table.take(ticket.id);
            let result = match identified {
                Err(error) => Err(error),
                Ok(()) if !wanted => Err(DeviceError::tool(CLOSED_MEANWHILE)),
                Ok(()) => Ok(()),
            };
            let leaving = if result.is_ok() {
                let s = &opened.session;
                let (host, device) = (Some(s.host_id.as_str()), Some(s.device_id.as_str()));
                let (replaced, kept) = std::mem::take(&mut table.open)
                    .into_iter()
                    .partition(|open| selects(&open.session, &s.thread_id, host, device));
                table.open = kept;
                opened.command = Some((conn_support::uuid_v4(), ticket.owner.clone()));
                table.open.push(opened.clone());
                replaced
            } else {
                vec![opened.clone()]
            };
            table.leaving.extend(leaving.iter().cloned());
            (result, leaving)
        };
        for old in leaving {
            self.release(old).await;
        }
        result.map(|()| opened)
    }

    /// Closes a session nobody uses. While the host gets no answer for it from the Hub, it is
    /// tried again behind the caller's back, until the host ends it as idle.
    async fn release(self: &Arc<Self>, session: MacSession) {
        if self.left(&session).await {
            return;
        }
        let this = self.clone();
        tokio::spawn(async move {
            let mut wait = RELEASE_RETRY;
            while session.used.elapsed() < IDLE {
                tokio::time::sleep(wait).await;
                if this.left(&session).await {
                    return;
                }
                wait = (wait * 2).min(MAX_RELEASE_RETRY);
            }
            this.forget(&session.id);
        });
    }

    /// Asks for the close of a session in [`Table::leaving`]. Whether it has ended, also by a
    /// refusal, which ends every session on its Mac.
    async fn left(&self, session: &MacSession) -> bool {
        let _ = self.end(session).await;
        let table = crate::lock(&self.table);
        !table.leaving.iter().any(|open| open.id == session.id)
    }

    /// Finds the ID of the emulator this session started: a stopped one goes by its name, a
    /// running one by its serial.
    async fn identify(&self, opened: &mut MacSession) -> Result<(), DeviceError> {
        let devices = self
            .inventory(&opened.mac)
            .await
            .map_err(|denied| DeviceError::tool(denied.text(&opened.mac)))?;
        let mut running = devices.into_iter().filter(|d| {
            d.booted && d.platform == opened.device.platform && d.name == opened.device.name
        });
        let (Some(only), None) = (running.next(), running.next()) else {
            return Err(DeviceError::tool(format!(
                "{} was started on {}, but the Mac does not list it as one running device. Call device_list and open it by its current id.",
                opened.device.name, opened.mac
            )));
        };
        opened.session.device_id.clone_from(&only.id);
        opened.device = only;
        Ok(())
    }

    /// Ends the commands `provider_session_id` opened, and its `device_open` calls that run. The
    /// sessions stay the thread's.
    pub(crate) fn end_commands(&self, provider_session_id: &str) {
        let mut table = crate::lock(&self.table);
        table
            .opening
            .retain(|opening| opening.owner.provider_session_id != provider_session_id);
        for open in &mut table.open {
            open.command
                .take_if(|(_, owner)| owner.provider_session_id == provider_session_id);
        }
    }

    /// The thread's open sessions, oldest first.
    pub(crate) fn of_thread(&self, thread_id: &str) -> Vec<MacSession> {
        crate::lock(&self.table)
            .open
            .iter()
            .filter(|open| open.session.thread_id == thread_id && open.used.elapsed() < IDLE)
            .cloned()
            .collect()
    }

    fn by_command(&self, id: &str) -> Option<MacSession> {
        crate::lock(&self.table)
            .open
            .iter()
            .find(|open| open.command.as_ref().is_some_and(|(own, _)| own == id))
            .cloned()
    }

    pub(crate) fn command_owner(&self, id: &str) -> Option<CommandOwner> {
        let (_, owner) = self.by_command(id)?.command?;
        Some(owner)
    }

    /// Runs one input of the command `id`.
    pub(crate) async fn act(&self, id: &str, action: Action) -> Result<(), DeviceError> {
        let Some(open) = self.by_command(id) else {
            return Err(DeviceError::tool(crate::command::ENDED));
        };
        let request = Request::Action {
            session_id: open.id.clone(),
            action,
        };
        self.on_session(&open, &request)
            .await
            .map(|_| ())
            .map_err(|failure| failure.on(&open.mac))
    }

    /// A PNG of the session's screen.
    pub(crate) async fn screenshot(&self, open: &MacSession) -> Result<Vec<u8>, DeviceError> {
        let request = Request::Screenshot {
            session_id: open.id.clone(),
        };
        let answered = self.on_session(open, &request).await;
        let png = match answered.map_err(|failure| failure.on(&open.mac))? {
            Reply::Screenshot { png } => conn_support::base64::decode(&png),
            _ => None,
        };
        png.as_deref()
            .and_then(hub::extract_png)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| {
                DeviceError::operation("screenshot", "hub_rejected", "The Mac sent no whole PNG.")
            })
    }

    async fn on_session(&self, open: &MacSession, request: &Request) -> Result<Reply, Failure> {
        match self.ask(&open.mac, request, REPLY_TIMEOUT).await {
            Ok(Reply::Error { error }) => {
                if error == RelayError::SessionNotFound {
                    self.forget(&open.id);
                }
                Err(Failure::Device(error))
            }
            Ok(reply) => {
                let mut table = crate::lock(&self.table);
                if let Some(open) = table.open.iter_mut().find(|o| o.id == open.id) {
                    open.used = Instant::now();
                }
                Ok(reply)
            }
            Err(denied) => {
                self.follow(&open.mac, denied);
                if denied == Denied::Lost {
                    self.forget(&open.id);
                }
                Err(Failure::Access(denied))
            }
        }
    }

    fn forget(&self, id: &str) {
        let mut table = crate::lock(&self.table);
        table.open.retain(|open| open.id != id);
        table.leaving.retain(|open| open.id != id);
    }

    /// Drops the sessions the door ended with this answer.
    fn follow(&self, mac: &str, denied: Denied) {
        if denied.ends_access() {
            let mut table = crate::lock(&self.table);
            table.open.retain(|open| open.mac != mac);
            table.leaving.retain(|open| open.mac != mac);
        }
    }

    /// Closes the thread's sessions that match, and those still opening. Their commands end at
    /// once. A session the host could not be asked about stays, so that a later close ends it.
    pub(crate) async fn close(
        &self,
        thread_id: &str,
        host_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<(), DeviceError> {
        let closing = {
            let mut table = crate::lock(&self.table);
            table.opening.retain(|opening| match &opening.session {
                Some(session) => !selects(session, thread_id, host_id, device_id),
                // It has not chosen a device yet: only closing all of the thread's ends it.
                None => {
                    opening.owner.thread_id != thread_id || host_id.is_some() || device_id.is_some()
                }
            });
            table.end_matching(thread_id, host_id, device_id)
        };
        let mut failed = None;
        for open in closing {
            if let Err(error) = self.end(&open).await {
                failed.get_or_insert(error);
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Asks the door to close a session and forgets it once it has ended. An error says why it
    /// may still be open, or that the Hub refused, which ends it too.
    async fn end(&self, open: &MacSession) -> Result<(), DeviceError> {
        match self.on_session(open, &open.close()).await {
            Ok(_) => {
                self.forget(&open.id);
                Ok(())
            }
            // Ended before, which is what a close asks for.
            Err(Failure::Device(RelayError::SessionNotFound) | Failure::Access(Denied::Lost)) => {
                Ok(())
            }
            Err(error) => Err(error.on(&open.mac)),
        }
    }

    /// Closes what an ended thread still has open. An error means some of it is.
    pub(crate) async fn cleanup_thread(&self, thread_id: &str) -> Result<(), DeviceError> {
        let closed = self.close(thread_id, None, None).await;
        if self.of_thread(thread_id).is_empty() {
            return Ok(());
        }
        closed
    }

    /// Closes every session as the server stops, or they would count against the Instance's
    /// limit until they are idle. The caller bounds it.
    pub(crate) async fn close_all(self: &Arc<Self>) {
        let open = {
            let mut table = crate::lock(&self.table);
            table.opening.clear();
            let mut all = std::mem::take(&mut table.open);
            all.append(&mut table.leaving);
            all
        };
        let mut closing = tokio::task::JoinSet::new();
        for open in open {
            let this = self.clone();
            closing.spawn(async move {
                let _ = this.ask(&open.mac, &open.close(), REPLY_TIMEOUT).await;
            });
        }
        while closing.join_next().await.is_some() {}
    }
}
