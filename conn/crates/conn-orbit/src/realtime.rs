//! Live invalidations from the Orbit Hub: over its message bus (`bus`) when it offers one, else over
//! a single scoped NATS WebSocket.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::StreamExt as _;
use orbit_bus_client::proto::ticket::MAX_LEN as MAX_TICKET;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use url::Url;

use super::client::{OrbitTasksClient, TasksErrorReason, TasksInvalidation};
use super::hub::{HubRequest, HubTransport, platform_tls_config};

mod bus;
#[cfg(test)]
mod bus_tests;

const BATCH: Duration = Duration::from_millis(250);
const HANDSHAKE: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(5);
const REFRESH_EARLY: Duration = Duration::from_secs(30);
const GRANT_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// How often the follower reads the whole list again.
pub const ORBIT_TASKS_REFRESH: Duration = Duration::from_secs(30);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

/// App-wide Orbit Hub realtime notice, delivered over Orbit's message bus or NATS, so Nodes,
/// Instances, and profiles stay fresh in the background without polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrbitRealtimeEvent {
    /// A Node or Instance was created, updated, woken, stopped, deployed, or removed.
    FleetChanged,
    /// Re-read the bound profile after a notice or a poll without a live connection.
    ProfileChanged,
    /// Orbit Hub updated the fleet-wide pull request projection.
    PullRequestsInvalidated,
    /// Orbit Hub committed an annotation change somewhere in the fleet, or the follower may
    /// have missed one. The notice is opaque: re-read `GET /api/v1/annotations` with the
    /// stored annotation cursor, and read the full list when Hub answers
    /// `full_refresh_required`. The annotation cursor is separate from the realtime replay
    /// sequence.
    AnnotationsInvalidated,
}

/// Classifies non-task Orbit realtime events into app-wide invalidations.
#[must_use]
pub fn orbit_realtime_event(event: &str) -> Option<OrbitRealtimeEvent> {
    match event {
        "node.created"
        | "node.updated"
        | "node.deleted"
        | "instance.created"
        | "instance.updated"
        | "instance.deleted"
        | "conn.environment.updated"
        | "conn.environment.registered"
        | "conn.environment.removed" => Some(OrbitRealtimeEvent::FleetChanged),
        "conn.profile.updated" | "profile.updated" => Some(OrbitRealtimeEvent::ProfileChanged),
        "pull_request.invalidated" => Some(OrbitRealtimeEvent::PullRequestsInvalidated),
        "annotation.invalidated" => Some(OrbitRealtimeEvent::AnnotationsInvalidated),
        other if other.starts_with("deployment.") => Some(OrbitRealtimeEvent::FleetChanged),
        _ => None,
    }
}

/// A JSON object, also from a string that holds one.
fn realtime_object(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::String(text) => realtime_object(&serde_json::from_str(text).ok()?),
        Value::Object(map) => Some(map.clone()),
        _ => None,
    }
}

/// The invalidation a channel event asks for, if any.
pub fn orbit_task_notice(event: &str, data: &Value) -> Option<TasksInvalidation> {
    if event == "tasks.updated" {
        return Some(TasksInvalidation::List);
    }
    let payload = realtime_object(data)?;
    let id = match event {
        "task.created" | "task.updated" | "task.deleted" => payload.get("task_id"),
        "agent_thread.updated" => payload.get("task_group_id"),
        "task_group.updated" | "task_group.created" => payload.get("id"),
        _ => None,
    }?;
    let id = id.as_i64().filter(|id| *id > 0)?;
    Some(TasksInvalidation::Task(id))
}

/// The invalidation a NATS record event asks for, if any, read from the envelope's `data`.
/// A task group's own record ID stands in when its `data` has none.
///
/// `event` is any record envelope that serializes as Orbit's `RecordBroadcast` payload
/// (`type`, `id`, `data`), such as the `EventEnvelope` this helper took before the
/// `orbit-nats` pin was retired.
pub fn nats_task_notice<T: serde::Serialize + ?Sized>(event: &T) -> Option<TasksInvalidation> {
    let envelope = serde_json::to_value(event).ok()?;
    let name = envelope.get("type")?.as_str()?;
    let data = envelope.get("data").unwrap_or(&Value::Null);
    orbit_task_notice(name, data).or_else(|| match name {
        "task_group.created" | "task_group.updated" => {
            let id = envelope.get("id")?.as_i64()?;
            orbit_task_notice(name, &json!({ "id": id }))
        }
        _ => None,
    })
}

/// The app-wide notice a NATS record event asks for, if any.
///
/// `event` is any record envelope that serializes with a `type` name, as
/// [`nats_task_notice`] reads it.
pub fn nats_realtime_event<T: serde::Serialize + ?Sized>(event: &T) -> Option<OrbitRealtimeEvent> {
    let envelope = serde_json::to_value(event).ok()?;
    orbit_realtime_event(envelope.get("type")?.as_str()?)
}

pub fn nats_endpoint(config: &Map<String, Value>) -> Result<Option<Url>, NatsUrlError> {
    let raw = match config.get("url") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(raw)) => raw,
        Some(_) => return Err(NatsUrlError),
    };
    let raw = raw.trim();
    let url = Url::parse(raw).map_err(|_| NatsUrlError)?;
    if url.scheme() != "wss"
        || !explicit_wss_authority(raw)
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(NatsUrlError);
    }
    Ok(Some(url))
}

/// Whether `raw` starts with an explicit `wss://` authority: the prefix (any ASCII case)
/// followed by a host, not `/` or `\`, and no ASCII control character anywhere. URL parsing
/// normalizes `wss:///host`, `wss://\host` and `wss:host` to `wss://host/`, and strips tabs and
/// newlines before it reads the authority, so the parsed URL alone cannot tell them apart.
fn explicit_wss_authority(raw: &str) -> bool {
    !raw.bytes().any(|byte| byte.is_ascii_control())
        && raw
            .get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("wss://"))
        && raw
            .as_bytes()
            .get(6)
            .is_some_and(|next| *next != b'/' && *next != b'\\')
}

/// A realtime URL that is present but not a usable `wss://` URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Realtime URL is not a wss:// URL")]
pub struct NatsUrlError;

/// A running follower. Dropping it stops the connection and the poll.
#[derive(Debug)]
pub struct TasksFollower {
    status: watch::Receiver<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    profile_channel: watch::Sender<Option<String>>,
    profile_id: watch::Sender<Option<i64>>,
    /// Counts the calls of [`Self::retry_after_access_refresh`].
    access: watch::Sender<u64>,
    /// A refusal that another request met, and the attempt it belongs to.
    refused_elsewhere: watch::Sender<Option<(u64, TasksErrorReason)>>,
    /// Counts how often the Hub admitted this device.
    admitted: watch::Receiver<u64>,
    task: JoinHandle<()>,
}

impl TasksFollower {
    /// The current status, and changes to it.
    pub fn status(&self) -> watch::Receiver<TasksLiveStatus> {
        self.status.clone()
    }

    /// Subscribes to app-wide Orbit Hub notices (`FleetChanged`, `ProfileChanged`).
    pub fn subscribe_events(&self) -> broadcast::Receiver<OrbitRealtimeEvent> {
        self.events.subscribe()
    }

    /// Retains the legacy channel value for callers that persist it.
    pub fn set_profile_channel(&self, channel: Option<String>) {
        let normalized = channel
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        if *self.profile_channel.borrow() != normalized {
            self.profile_channel.send_replace(normalized);
        }
    }

    /// Reconnects to NATS when the bound profile changes. The message bus has one subject for all.
    pub fn set_profile_id(&self, id: Option<i64>) {
        self.profile_id.send_if_modified(|previous| {
            if *previous == id {
                return false;
            }
            *previous = id;
            true
        });
    }

    /// Returns the most recently set private Conn profile channel, if any.
    #[must_use]
    pub fn current_profile_channel(&self) -> Option<String> {
        self.profile_channel.borrow().clone()
    }

    /// Changes each time the Hub admits this device: it answered all that the follower asked, and refused nothing. That
    /// alone ends a refusal. The follower may still have nothing to follow with, and no connection.
    pub fn admitted(&self) -> watch::Receiver<u64> {
        self.admitted.clone()
    }

    /// Asks the Hub again after it refused this device. Call it once the device's access was
    /// refreshed: until then the follower sends nothing and does not poll. Without a refusal it
    /// does nothing.
    pub fn retry_after_access_refresh(&self) {
        self.access
            .send_modify(|refreshes| *refreshes = refreshes.wrapping_add(1));
    }

    /// The attempt that a request sent now belongs to, for [`Self::refused`].
    #[must_use]
    pub fn attempt(&self) -> u64 {
        *self.access.borrow()
    }

    /// Another request of `attempt` met the Hub's refusal of this device ([`device_refusal`]). The
    /// follower takes it as its own: it ends its connection and its request, reports the refusal and
    /// leaves the Hub alone until [`Self::retry_after_access_refresh`]. A refusal from before the last
    /// such call says nothing any more, and one the follower knows already is not reported again.
    pub fn refused(&self, attempt: u64, reason: TasksErrorReason) {
        if attempt == self.attempt() {
            self.refused_elsewhere.send_replace(Some((attempt, reason)));
        }
    }
}

impl Drop for TasksFollower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts one follower for Tasks, Fleet and the caller's bound profile.
pub fn follow_orbit_tasks(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
) -> TasksFollower {
    follow_orbit_tasks_with_refusal(runtime, client, |_| {})
}

/// [`follow_orbit_tasks`], and calls `on_refused` each time the Hub refuses this device:
/// [`TasksErrorReason::NotANode`] for `peer.identity_unknown`, [`TasksErrorReason::AccessRequired`]
/// for `node_access.required`. The status is [`TasksLiveStatus::Polling`] then, but nothing asks the
/// Hub until [`TasksFollower::retry_after_access_refresh`]. `on_refused` runs on the follower's own
/// task, so it must not block.
pub fn follow_orbit_tasks_with_refusal(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    on_refused: impl Fn(TasksErrorReason) + Send + Sync + 'static,
) -> TasksFollower {
    follow(runtime, client, Box::new(on_refused), Timing::default())
}

/// [`follow_orbit_tasks_with_refusal`] that waits for each answer of the Hub, however long it takes. The
/// follower's limit counts real time, so a test that holds an answer back would otherwise see the Hub asked
/// again once the computer is busy enough.
#[cfg(any(test, feature = "testkit"))]
pub fn follow_orbit_tasks_patiently(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    on_refused: impl Fn(TasksErrorReason) + Send + Sync + 'static,
) -> TasksFollower {
    let timing = Timing {
        handshake: Duration::from_secs(60 * 60),
        ..Timing::default()
    };
    follow(runtime, client, Box::new(on_refused), timing)
}

type OnRefused = Box<dyn Fn(TasksErrorReason) + Send + Sync>;

fn follow(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    on_refused: OnRefused,
    timing: Timing,
) -> TasksFollower {
    let (sender, status) = watch::channel(TasksLiveStatus::Connecting);
    let (events, _) = broadcast::channel(64);
    let (profile_channel, _) = watch::channel(None);
    let (profile_id, profile) = watch::channel(None);
    let (access, access_rx) = watch::channel(0);
    let (refused_elsewhere, told) = watch::channel(None);
    let (admits, admitted) = watch::channel(0);
    let outlet_events = events.clone();
    let task = runtime.spawn(async move {
        let follower = Follower {
            transport: client.transport(),
            status: sender,
            outlet: Outlet::new(client, outlet_events, timing.poll),
            profile,
            access: access_rx,
            told,
            admits,
            on_refused,
            timing,
        };
        follower.run().await;
    });
    TasksFollower {
        status,
        events,
        profile_channel,
        profile_id,
        access,
        refused_elsewhere,
        admitted,
        task,
    }
}

/// How long the follower waits for what. Tests wait less.
#[derive(Debug, Clone, Copy)]
struct Timing {
    /// One request to the Hub, or one attempt to connect.
    handshake: Duration,
    /// The first pause before the Hub is asked again. It doubles up to the longest.
    retry: Duration,
    longest_retry: Duration,
    /// How long before its end a bus ticket is renewed: enough for a few attempts.
    renew_early: Duration,
    /// How long a bus this client is on may be offered no more before it is gone. A Hub that restarts, or
    /// moves to another bus, offers none until it is on it.
    unoffered: Duration,
    poll: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            handshake: HANDSHAKE,
            retry: RETRY,
            longest_retry: Duration::from_secs(30),
            renew_early: Duration::from_secs(60),
            unoffered: Duration::from_secs(30),
            poll: ORBIT_TASKS_REFRESH,
        }
    }
}

#[derive(Deserialize)]
struct Grant {
    /// For NATS. Empty from a Hub that has only the bus.
    #[serde(default)]
    token: String,
    expires_at: u64,
    replay: Option<Replay>,
    /// For the bus.
    ticket: Option<String>,
}

impl Grant {
    /// The ticket's bytes; none when the grant has no usable one.
    fn ticket(&self) -> Option<Vec<u8>> {
        let ticket = URL_SAFE_NO_PAD.decode(self.ticket.as_deref()?).ok()?;
        (1..=MAX_TICKET).contains(&ticket.len()).then_some(ticket)
    }

    /// When to renew the ticket, `early` before it ends. The bus decides when that is: a device whose
    /// clock is wrong asks more often, and never without a pause.
    fn renew_at(&self, early: Duration) -> Instant {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let left = Duration::from_secs(self.expires_at)
            .saturating_sub(now)
            .min(GRANT_LIFETIME);
        Instant::now() + left.saturating_sub(early).max(early)
    }
}

#[derive(Deserialize)]
struct Replay {
    stream: String,
    subject: String,
    inbox_prefix: String,
    after: u64,
}

/// Why the Hub gave nothing to follow with.
enum GrantError {
    CursorUnavailable,
    /// It refuses this device until its access is refreshed.
    Refused(TasksErrorReason),
    /// It admits this device, and what it offers cannot be used.
    NothingUsable,
    Unavailable,
}

/// The refusal of this device in an answer, if it is one.
fn device_refused(status: u16, answer: &Value) -> Option<TasksErrorReason> {
    device_refusal(status, answer["error"]["code"].as_str()?)
}

/// Why the Hub refuses this device, when an error with `status` and `code` says that it does.
#[must_use]
pub fn device_refusal(status: u16, code: &str) -> Option<TasksErrorReason> {
    if !matches!(status, 401 | 403) {
        return None;
    }
    match code {
        "peer.identity_unknown" => Some(TasksErrorReason::NotANode),
        "node_access.required" => Some(TasksErrorReason::AccessRequired),
        _ => None,
    }
}

async fn get_config(transport: &dyn HubTransport) -> Result<Map<String, Value>, GrantError> {
    let response = transport
        .send(HubRequest::get("/realtime").at_root())
        .await
        .map_err(|_| GrantError::Unavailable)?;
    let mut body: Value =
        serde_json::from_str(&response.body).map_err(|_| GrantError::Unavailable)?;
    if let Some(reason) = device_refused(response.status, &body) {
        return Err(GrantError::Refused(reason));
    }
    match body["data"].take() {
        Value::Object(config) if response.status == 200 => Ok(config),
        _ => Err(GrantError::Unavailable),
    }
}

/// How the Hub says its notices are heard.
enum Route {
    Bus(bus::Offer),
    Nats(Map<String, Value>),
}

/// Asks the Hub how to follow it. NATS is only for a Hub that offers no bus: one it offers and this
/// client cannot use is no reason to go there.
async fn discover(transport: &dyn HubTransport) -> Result<Route, GrantError> {
    let config = get_config(transport).await?;
    if config.get("auth_endpoint").and_then(Value::as_str) != Some("/api/v1/realtime/auth") {
        return Err(GrantError::NothingUsable);
    }
    match config.get("bus") {
        None | Some(Value::Null) => match nats_endpoint(&config) {
            Ok(Some(_)) => Ok(Route::Nats(config)),
            _ => Err(GrantError::NothingUsable),
        },
        Some(offered) => bus::Offer::read(offered).map(Route::Bus).map_err(|why| {
            log::warn!("The Orbit Hub offers a message bus this client cannot use: {why}");
            GrantError::NothingUsable
        }),
    }
}

async fn get_grant(
    transport: &dyn HubTransport,
    profile: Option<i64>,
    after: Option<u64>,
) -> Result<Grant, GrantError> {
    let body = profile.map_or_else(
        || json!({}),
        |profile| json!({"profile": profile, "replay": {"after": after}}),
    );
    let response = transport
        .send(
            HubRequest::post("/realtime/auth")
                .at_root()
                .with_body(body.to_string()),
        )
        .await
        .map_err(|_| GrantError::Unavailable)?;
    let value: Value = serde_json::from_str(&response.body).map_err(|_| GrantError::Unavailable)?;
    if let Some(reason) = device_refused(response.status, &value) {
        return Err(GrantError::Refused(reason));
    }
    if response.status != 200 {
        return Err(
            if response.status == 409 && value["error"]["code"] == "realtime.cursor_unavailable" {
                GrantError::CursorUnavailable
            } else {
                GrantError::Unavailable
            },
        );
    }
    serde_json::from_value(value["data"].clone()).map_err(|_| GrantError::Unavailable)
}

#[derive(Default)]
struct Cursor {
    scope: Option<(String, i64)>,
    after: Option<u64>,
}

struct Live {
    client: async_nats::Client,
    subscription: async_nats::Subscriber,
    lost: watch::Receiver<bool>,
    replay: Option<Replay>,
    inbox: Option<String>,
    remaining: u16,
    refresh_at: Instant,
}

/// Connects to the NATS that `config` names.
async fn open(
    transport: &dyn HubTransport,
    config: &Map<String, Value>,
    cursor: &mut Cursor,
) -> Result<Live, GrantError> {
    let (_, prefix, profile) = subjects(config).ok_or(GrantError::NothingUsable)?;
    let scope = profile.map(|id| (prefix.to_owned(), id));
    if cursor.scope != scope {
        *cursor = Cursor { scope, after: None };
    }
    let grant = match get_grant(transport, profile, cursor.after).await {
        Err(GrantError::CursorUnavailable) => {
            cursor.after = None;
            get_grant(transport, profile, None).await?
        }
        grant => grant?,
    };
    connect(config, grant, profile, cursor)
        .await
        .ok_or(GrantError::NothingUsable)
}

/// The fleet's subject in `config`, its prefix, and the caller's bound profile.
fn subjects(config: &Map<String, Value>) -> Option<(&str, &str, Option<i64>)> {
    let subjects = config.get("subjects")?;
    let fleet = subjects.get("fleet")?.as_str()?;
    let prefix = fleet.strip_suffix(".events.>")?;
    let profile = subjects["profile"].as_str().and_then(|subject| {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".profiles.")?
            .strip_suffix(".>")?
            .parse()
            .ok()
    });
    Some((fleet, prefix, profile))
}

async fn connect(
    config: &Map<String, Value>,
    grant: Grant,
    profile: Option<i64>,
    cursor: &mut Cursor,
) -> Option<Live> {
    let url = nats_endpoint(config).ok()??;
    let (fleet, _, _) = subjects(config)?;
    if grant.token.is_empty() || grant.replay.is_some() != profile.is_some() {
        return None;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let refresh_at = Instant::now()
        + Duration::from_secs(grant.expires_at)
            .checked_sub(now)?
            .min(GRANT_LIFETIME)
            .checked_sub(REFRESH_EARLY)?;
    let (lost_tx, lost) = watch::channel(false);
    // Give each socket one CONNECT credential. The follower issues a fresh grant after a
    // disconnect, even if async-nats attempts to reconnect the old client first.
    let token = std::sync::Mutex::new(Some(grant.token));
    let mut options = async_nats::ConnectOptions::with_auth_callback(move |_| {
        let auth = token
            .lock()
            .ok()
            .and_then(|mut token| token.take())
            .map(|token| {
                let mut auth = async_nats::Auth::new();
                auth.token = Some(token);
                auth
            })
            .ok_or_else(|| async_nats::AuthError::new("A fresh Orbit realtime grant is required"));
        std::future::ready(auth)
    })
    .tls_client_config(platform_tls_config().ok()?)
    .ignore_discovered_servers()
    .connection_timeout(HANDSHAKE)
    .max_reconnects(1)
    .name("conn")
    .event_callback(move |event| {
        if matches!(
            event,
            async_nats::Event::Disconnected | async_nats::Event::Closed
        ) {
            lost_tx.send_replace(true);
        }
        std::future::ready(())
    });
    if let Some(replay) = &grant.replay {
        options = options.custom_inbox_prefix(&replay.inbox_prefix);
    }
    let client = options.connect(url.as_str()).await.ok()?;
    let (subscription, inbox) = if let Some(replay) = &grant.replay {
        let inbox = client.new_inbox();
        let subscription = client.subscribe(inbox.clone()).await.ok()?;
        cursor.after = Some(replay.after);
        (subscription, Some(inbox))
    } else {
        (client.subscribe(fleet.to_owned()).await.ok()?, None)
    };
    client.flush().await.ok()?;
    Some(Live {
        client,
        subscription,
        lost,
        replay: grant.replay,
        inbox,
        remaining: 0,
        refresh_at,
    })
}

const PULL_BATCH: u16 = 64;

impl Live {
    /// Reads one frame. A pull's count stays on the connection across select cancellations.
    async fn next(&mut self) -> Option<(Option<u64>, Option<RecordNotice>)> {
        loop {
            if self.remaining == 0
                && let (Some(replay), Some(inbox)) = (&self.replay, &self.inbox)
            {
                self.client
                    .publish_with_reply(
                        replay.subject.clone(),
                        inbox.clone(),
                        json!({"batch": PULL_BATCH}).to_string().into(),
                    )
                    .await
                    .ok()?;
                self.remaining = PULL_BATCH;
            }
            let message = self.subscription.next().await?;
            match message.status {
                Some(async_nats::StatusCode::TIMEOUT | async_nats::StatusCode::NOT_FOUND) => {
                    self.remaining = 0;
                    continue;
                }
                Some(_) => return None,
                None => {}
            }
            let Some(replay) = &self.replay else {
                return Some((None, serde_json::from_slice(&message.payload).ok()));
            };
            self.remaining = self.remaining.checked_sub(1)?;
            let message = async_nats::jetstream::Message {
                message,
                context: async_nats::jetstream::new(self.client.clone()),
            };
            let info = message.info().ok()?;
            if info.stream != replay.stream {
                return None;
            }
            return Some((
                Some(info.stream_sequence),
                serde_json::from_slice(&message.payload).ok(),
            ));
        }
    }
}

#[derive(Deserialize)]
struct RecordNotice {
    #[serde(rename = "type")]
    kind: String,
    id: Value,
    data: Value,
}

impl RecordNotice {
    fn apply(self, pending: &mut Pending) {
        let mut task = orbit_task_notice(&self.kind, &self.data);
        if task.is_none()
            && matches!(
                self.kind.as_str(),
                "task.created" | "task.updated" | "task.deleted"
            )
        {
            task = orbit_task_notice(&self.kind, &json!({"task_id": self.id}));
        }
        if let Some(task) = task {
            pending.enqueue(task);
        }
        if let Some(event) = orbit_realtime_event(&self.kind) {
            pending.enqueue_orbit_event(event);
        }
    }
}

#[derive(Default)]
struct Pending {
    batch: Option<TasksInvalidation>,
    fleet_dirty: bool,
    profile_dirty: bool,
    pull_requests_dirty: bool,
    annotations_dirty: bool,
    batch_at: Option<Instant>,
}

impl Pending {
    fn enqueue(&mut self, target: TasksInvalidation) {
        self.batch = Some(match self.batch {
            None => target,
            Some(current) if current == target => current,
            Some(_) => TasksInvalidation::List,
        });
        if self.batch_at.is_none() {
            self.batch_at = Some(Instant::now() + BATCH);
        }
    }

    fn enqueue_orbit_event(&mut self, event: OrbitRealtimeEvent) {
        match event {
            OrbitRealtimeEvent::FleetChanged => self.fleet_dirty = true,
            OrbitRealtimeEvent::ProfileChanged => self.profile_dirty = true,
            OrbitRealtimeEvent::PullRequestsInvalidated => self.pull_requests_dirty = true,
            OrbitRealtimeEvent::AnnotationsInvalidated => self.annotations_dirty = true,
        }
        if self.batch_at.is_none() {
            self.batch_at = Some(Instant::now() + BATCH);
        }
    }

    fn flush(&mut self, client: &OrbitTasksClient, events: &broadcast::Sender<OrbitRealtimeEvent>) {
        self.batch_at = None;
        if let Some(target) = self.batch.take() {
            client.invalidate(target);
        }
        if std::mem::take(&mut self.fleet_dirty) {
            let _ = events.send(OrbitRealtimeEvent::FleetChanged);
        }
        if std::mem::take(&mut self.profile_dirty) {
            let _ = events.send(OrbitRealtimeEvent::ProfileChanged);
        }
        if std::mem::take(&mut self.pull_requests_dirty) {
            let _ = events.send(OrbitRealtimeEvent::PullRequestsInvalidated);
        }
        if std::mem::take(&mut self.annotations_dirty) {
            let _ = events.send(OrbitRealtimeEvent::AnnotationsInvalidated);
        }
    }

    /// Asks every consumer for an authoritative read. Runs on each new connection, which
    /// covers a first connect, a reconnect after missed frames, and a replay cursor that
    /// Orbit no longer retains (`realtime.cursor_unavailable`).
    fn refresh_all(&mut self) {
        self.enqueue(TasksInvalidation::List);
        self.enqueue_orbit_event(OrbitRealtimeEvent::FleetChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::PullRequestsInvalidated);
        self.enqueue_orbit_event(OrbitRealtimeEvent::AnnotationsInvalidated);
    }

    /// The periodic poll. Without a live connection no notice can arrive, so annotation
    /// consumers read again too.
    fn poll(&mut self, live: bool) {
        self.enqueue(TasksInvalidation::List);
        if !live {
            self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
            self.enqueue_orbit_event(OrbitRealtimeEvent::AnnotationsInvalidated);
        }
    }
}

/// Hands on what changed: in batches, and by the clock while no notice can arrive.
struct Outlet {
    client: OrbitTasksClient,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    pending: Pending,
    poll: tokio::time::Interval,
}

impl Outlet {
    fn new(
        client: OrbitTasksClient,
        events: broadcast::Sender<OrbitRealtimeEvent>,
        every: Duration,
    ) -> Self {
        let mut poll = tokio::time::interval_at(Instant::now() + every, every);
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            client,
            events,
            pending: Pending::default(),
            poll,
        }
    }

    fn flush(&mut self) {
        self.pending.flush(&self.client, &self.events);
    }

    /// Never returns. It loses nothing when it is dropped.
    async fn tend(&mut self, polls: Polls) {
        loop {
            tokio::select! {
                () = async {
                    match self.pending.batch_at {
                        Some(deadline) => sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => self.flush(),
                _ = self.poll.tick(), if !matches!(polls, Polls::Never) => {
                    self.pending.poll(matches!(polls, Polls::Live));
                    self.flush();
                }
            }
        }
    }
}

/// What the periodic poll reads.
#[derive(Clone, Copy)]
enum Polls {
    /// Nothing: the bus tells of every change.
    Never,
    /// The tasks, beside live NATS.
    Live,
    /// All that no notice tells of now.
    Away,
}

/// What the follower does next.
enum Next {
    /// Ask the Hub again.
    Ask,
    /// The Hub offers no bus.
    Nats(Map<String, Value>),
    Refused(TasksErrorReason),
}

/// What the Hub answered one that follows, or wants to follow, the bus.
enum Asked {
    /// The bus is where it was, and the connection there has a new ticket.
    Renewed {
        renew_at: Instant,
    },
    /// The bus is new, or somewhere else.
    Bus {
        offer: bus::Offer,
        ticket: Vec<u8>,
        renew_at: Instant,
    },
    Nats(Map<String, Value>),
}

/// Asks how to follow the Hub, and for a ticket when that is over the bus. `session` is the one that
/// goes on when the bus did not move.
async fn ask(
    transport: Arc<dyn HubTransport>,
    session: Option<(bus::Offer, orbit_bus_client::Client)>,
    timing: Timing,
) -> Result<Asked, GrantError> {
    let asked = async {
        match discover(&*transport).await? {
            Route::Nats(config) => Ok(Err(config)),
            Route::Bus(offer) => {
                let grant = get_grant(&*transport, None, None).await?;
                Ok(Ok((offer, grant)))
            }
        }
    };
    let asked = timeout(timing.handshake, asked).await;
    let (offer, grant) = match asked.unwrap_or(Err(GrantError::Unavailable))? {
        Ok(bus) => bus,
        Err(config) => return Ok(Asked::Nats(config)),
    };
    let Some(ticket) = grant.ticket() else {
        log::info!("The Orbit Hub offers a message bus, but gave no ticket for it");
        return Err(GrantError::NothingUsable);
    };
    let renew_at = grant.renew_at(timing.renew_early);
    let Some((_, client)) = session.filter(|(own, _)| *own == offer) else {
        return Ok(Asked::Bus {
            offer,
            ticket,
            renew_at,
        });
    };
    // Without a connection there is nobody to answer: the next one uses the new ticket.
    let limit = if client.status().borrow().connected.is_some() {
        timing.handshake
    } else {
        Duration::ZERO
    };
    let renewed = timeout(limit, client.refresh_ticket(ticket)).await;
    if let Ok(Err(orbit_bus_client::Error::Refused(_))) = renewed {
        return Err(GrantError::Unavailable);
    }
    Ok(Asked::Renewed { renew_at })
}

/// The pauses between attempts.
struct Backoff {
    timing: Timing,
    next: Duration,
}

impl Backoff {
    fn new(timing: Timing) -> Self {
        Self {
            timing,
            next: timing.retry,
        }
    }

    fn reset(&mut self) {
        self.next = self.timing.retry;
    }

    /// When to try again.
    fn again(&mut self) -> Instant {
        let pause = self.next;
        self.next = (pause * 2).min(self.timing.longest_retry);
        Instant::now() + pause
    }
}

/// Waits for a refusal that another request of the current attempt met.
async fn refused_elsewhere(
    mut told: watch::Receiver<Option<(u64, TasksErrorReason)>>,
    access: &watch::Receiver<u64>,
) -> (u64, TasksErrorReason) {
    let refusal = told
        .wait_for(|told| told.is_some_and(|(attempt, _)| attempt == *access.borrow()))
        .await
        .ok()
        .and_then(|told| *told);
    match refusal {
        Some(refusal) => refusal,
        // Its handle is gone, and this task with it.
        None => std::future::pending().await,
    }
}

struct Follower {
    transport: Arc<dyn HubTransport>,
    status: watch::Sender<TasksLiveStatus>,
    outlet: Outlet,
    profile: watch::Receiver<Option<i64>>,
    access: watch::Receiver<u64>,
    told: watch::Receiver<Option<(u64, TasksErrorReason)>>,
    admits: watch::Sender<u64>,
    on_refused: OnRefused,
    timing: Timing,
}

impl Follower {
    async fn run(mut self) {
        let mut cursor = Cursor::default();
        let (told, access) = (self.told.clone(), self.access.clone());
        loop {
            let refused = tokio::select! {
                biased;
                (attempt, reason) = refused_elsewhere(told.clone(), &access) => {
                    // Unless access was refreshed just now.
                    (*self.access.borrow_and_update() == attempt).then_some(reason)
                }
                reason = self.follow(&mut cursor) => Some(reason),
            };
            if let Some(reason) = refused {
                self.wait_for_access(reason).await;
            }
        }
    }

    /// Follows the Hub until it refuses this device. Dropped, it leaves the Hub and the bus.
    async fn follow(&mut self, cursor: &mut Cursor) -> TasksErrorReason {
        loop {
            let mut next = Box::pin(self.follow_bus()).await;
            if let Next::Nats(config) = next {
                next = Box::pin(self.follow_nats(&config, cursor)).await;
            }
            if let Next::Refused(reason) = next {
                return reason;
            }
        }
    }

    /// Asks the Hub how to follow it, and follows the bus for as long as it offers one. A bus that
    /// cannot be used is tried again. Once the Hub leaves the bus it is asked where to go on.
    async fn follow_bus(&mut self) -> Next {
        let mut link: Option<bus::Link> = None;
        let mut live = false;
        let mut backoff = Backoff::new(self.timing);
        let mut ask_at = Instant::now();
        let mut renew_at = ask_at;
        // Since when the Hub offers no bus, while this client is on one.
        let mut unoffered: Option<Instant> = None;
        let mut asking: Option<Pin<Box<dyn Future<Output = Result<Asked, GrantError>> + Send>>> =
            None;
        loop {
            let polls = if live { Polls::Never } else { Polls::Away };
            tokio::select! {
                () = sleep_until(ask_at), if asking.is_none() => {
                    // Access that was refreshed before this request is no news after it.
                    self.access.borrow_and_update();
                    asking = Some(Box::pin(ask(
                        Arc::clone(&self.transport),
                        link.as_ref().map(bus::Link::session),
                        self.timing,
                    )));
                }
                answer = async {
                    match &mut asking {
                        Some(asking) => asking.await,
                        None => std::future::pending().await,
                    }
                } => {
                    asking = None;
                    // Over NATS the grant decides, which comes later.
                    if matches!(
                        answer,
                        Ok(Asked::Bus { .. } | Asked::Renewed { .. }) | Err(GrantError::NothingUsable)
                    ) {
                        self.is_admitted();
                    }
                    match answer {
                        Ok(Asked::Nats(config)) => {
                            let since = *unoffered.get_or_insert_with(Instant::now);
                            if !live || since.elapsed() >= self.timing.unoffered {
                                return Next::Nats(config);
                            }
                            ask_at = backoff.again();
                        }
                        Err(GrantError::Refused(reason)) => return Next::Refused(reason),
                        Ok(Asked::Renewed { renew_at: at }) => {
                            unoffered = None;
                            renew_at = at;
                            // Without the Hub the bus may still be about to move.
                            if live && link.as_ref().is_some_and(bus::Link::has_hub) {
                                backoff.reset();
                                ask_at = at;
                            } else {
                                ask_at = backoff.again();
                            }
                        }
                        Ok(Asked::Bus { offer, ticket, renew_at: at }) => {
                            if live {
                                self.lost();
                            }
                            live = false;
                            unoffered = None;
                            renew_at = at;
                            // The former one leaves its bus first.
                            drop(link.take());
                            link = bus::Link::open(offer, ticket, self.timing.retry);
                            ask_at = backoff.again();
                        }
                        Err(
                            GrantError::CursorUnavailable
                            | GrantError::Unavailable
                            | GrantError::NothingUsable,
                        ) => {
                            if !live {
                                self.status.send_replace(TasksLiveStatus::Polling);
                            }
                            ask_at = backoff.again();
                        }
                    }
                }
                change = async {
                    match &mut link {
                        Some(link) => link.changed().await,
                        None => std::future::pending().await,
                    }
                } => match change {
                    bus::Change::Open => {
                        live = true;
                        unoffered = None;
                        backoff.reset();
                        ask_at = if link.as_ref().is_some_and(bus::Link::has_hub) {
                            renew_at
                        } else {
                            backoff.again()
                        };
                        self.status.send_replace(TasksLiveStatus::Live);
                        self.outlet.pending.refresh_all();
                    }
                    bus::Change::Notice(notice) => notice.apply(&mut self.outlet.pending),
                    bus::Change::Missed => self.outlet.pending.refresh_all(),
                    bus::Change::HubAway => {
                        if live {
                            ask_at = backoff.again();
                        }
                    }
                    bus::Change::HubBack => {
                        // One that hears nothing yet reads everything once it does.
                        if live {
                            unoffered = None;
                            backoff.reset();
                            ask_at = renew_at;
                            self.outlet.pending.refresh_all();
                        }
                    }
                    bus::Change::Lost => {
                        if live {
                            live = false;
                            self.lost();
                            // The Hub seemed to leave as well.
                            backoff.reset();
                            // It connects again on its own, unless the bus moved or lets it in no more.
                            ask_at = backoff.again();
                        } else {
                            self.status.send_replace(TasksLiveStatus::Polling);
                        }
                    }
                },
                () = self.outlet.tend(polls) => {}
            }
        }
    }

    /// No notice can arrive any more: the poll begins.
    fn lost(&mut self) {
        self.status.send_replace(TasksLiveStatus::Polling);
        self.outlet.poll.reset();
    }

    /// Follows over the NATS that `config` names until it is time to ask the Hub again.
    async fn follow_nats(&mut self, config: &Map<String, Value>, cursor: &mut Cursor) -> Next {
        let opened = tokio::select! {
            result = timeout(HANDSHAKE, open(&*self.transport, config, cursor)) => {
                result.unwrap_or(Err(GrantError::Unavailable))
            }
            Ok(()) = self.profile.changed() => return Next::Ask,
        };
        if matches!(opened, Ok(_) | Err(GrantError::NothingUsable)) {
            self.is_admitted();
        }
        let mut live = match opened {
            Ok(live) => Some(live),
            Err(GrantError::Refused(reason)) => return Next::Refused(reason),
            Err(
                GrantError::CursorUnavailable | GrantError::Unavailable | GrantError::NothingUsable,
            ) => None,
        };
        let polls = if live.is_some() {
            self.status.send_replace(TasksLiveStatus::Live);
            self.outlet.pending.refresh_all();
            Polls::Live
        } else {
            self.status.send_replace(TasksLiveStatus::Polling);
            Polls::Away
        };
        let retry = live
            .as_ref()
            .map_or_else(|| Instant::now() + RETRY, |live| live.refresh_at);
        let mut lost = live.as_ref().map(|live| live.lost.clone());
        let disconnected = loop {
            tokio::select! {
                () = sleep_until(retry) => break false,
                Ok(()) = self.profile.changed() => break false,
                () = async {
                    if let Some(lost) = &mut lost {
                        let _ = lost.wait_for(|lost| *lost).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break true,
                frame = async {
                    match &mut live {
                        Some(live) if live.replay.is_some() => {
                            timeout(Duration::from_secs(12), live.next()).await.ok().flatten()
                        }
                        Some(live) => live.next().await,
                        None => std::future::pending().await,
                    }
                } => match frame {
                    Some((sequence, event)) => {
                        if let Some(event) = event {
                            event.apply(&mut self.outlet.pending);
                        }
                        if sequence.is_some() {
                            cursor.after = sequence;
                        }
                    }
                    None => break true,
                },
                () = self.outlet.tend(polls) => {}
            }
        };
        drop(live);
        self.outlet.flush();
        if disconnected {
            self.status.send_replace(TasksLiveStatus::Polling);
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                _ = self.profile.changed() => {}
            }
        }
        Next::Ask
    }

    fn is_admitted(&self) {
        self.admits
            .send_modify(|admitted| *admitted = admitted.wrapping_add(1));
    }

    /// Reports the refusal and leaves the Hub alone until this device's access is refreshed: no
    /// retry, and no poll that has others ask it.
    async fn wait_for_access(&mut self, reason: TasksErrorReason) {
        self.outlet.pending = Pending::default();
        self.status.send_replace(TasksLiveStatus::Polling);
        (self.on_refused)(reason);
        if self.access.changed().await.is_err() {
            // Its handle is gone, and this task with it.
            std::future::pending::<()>().await;
        }
        self.status.send_replace(TasksLiveStatus::Connecting);
        self.outlet.poll.reset();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::hub::{BoxFuture, HubError, HubMethod, HubResponse};

    /// A Hub that never answers, and counts how often it was asked.
    #[derive(Default)]
    struct Silent(std::sync::atomic::AtomicUsize);

    impl HubTransport for Silent {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::pending())
        }
    }

    /// Without an answer the follower asks again after its limit and a pause. The patient one keeps to its
    /// one question.
    #[tokio::test(start_paused = true)]
    async fn only_a_patient_follower_keeps_to_one_unanswered_question() {
        let runtime = tokio::runtime::Handle::current();
        for (patient, asked) in [(false, 2), (true, 1)] {
            let hub = Arc::new(Silent::default());
            let client = OrbitTasksClient::new(hub.clone());
            let _follower = if patient {
                follow_orbit_tasks_patiently(&runtime, client, |_| {})
            } else {
                follow_orbit_tasks_with_refusal(&runtime, client, |_| {})
            };
            tokio::time::sleep(HANDSHAKE + RETRY + Duration::from_secs(5)).await;
            let count = hub.0.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(count, asked, "patient: {patient}");
        }
    }

    struct Hub(Mutex<Vec<HubRequest>>);

    impl HubTransport for Hub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            let mut requests = self.0.lock().unwrap();
            assert!(request.root);
            let result = match requests.len() {
                0 => {
                    assert_eq!(request.method, HubMethod::Get);
                    assert_eq!(request.path, "/realtime");
                    (
                        200,
                        json!({"data":{
                            "url":"wss://nats.example.test:4223/", "subjects":{"fleet":"omega.events.>","profile":"omega.profiles.7.>"},
                            "auth_endpoint":"/api/v1/realtime/auth",
                        }}),
                    )
                }
                1 | 2 => {
                    assert_eq!(request.method, HubMethod::Post);
                    assert_eq!(request.path, "/realtime/auth");
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                    assert_eq!(body["profile"], 7);
                    if requests.len() == 1 {
                        assert_eq!(body["replay"]["after"], 41);
                        (409, json!({"error":{"code":"realtime.cursor_unavailable"}}))
                    } else {
                        assert!(body["replay"]["after"].is_null());
                        // A grant with no replay payload must be refused for a bound profile.
                        (
                            200,
                            json!({"data":{"token":"signed","expires_at":u64::MAX}}),
                        )
                    }
                }
                _ => panic!("unexpected call"),
            };
            requests.push(request);
            Box::pin(async move {
                Ok(HubResponse {
                    status: result.0,
                    body: result.1.to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_stale_scoped_cursor_is_replaced_through_the_grant_endpoint() {
        let transport = Hub(Mutex::new(Vec::new()));
        let mut cursor = Cursor {
            scope: Some(("omega".to_owned(), 7)),
            after: Some(41),
        };
        let Ok(Route::Nats(config)) = discover(&transport).await else {
            panic!("a Hub without a bus is followed over NATS");
        };
        assert!(open(&transport, &config, &mut cursor).await.is_err());
        assert_eq!(transport.0.lock().unwrap().len(), 3);
        assert!(cursor.after.is_none());
    }

    #[test]
    fn decodes_omega_events_and_refuses_insecure_or_secret_urls() {
        let mut pending = Pending::default();
        for event in [
            json!({"type":"task.updated","id":4,"data":{"task_id":4}}),
            json!({"type":"instance.updated","id":5,"data":{}}),
            json!({"type":"conn.profile.updated","id":7,"data":{"profile_id":7,"version":8}}),
        ] {
            serde_json::from_value::<RecordNotice>(event)
                .unwrap()
                .apply(&mut pending);
        }
        assert_eq!(pending.batch, Some(TasksInvalidation::Task(4)));
        assert!(pending.fleet_dirty && pending.profile_dirty);
        for bad in [
            "ws://nats.test",
            "wss://nats.test?token=bad",
            "wss:///nats.test",
            "wss://user@nats.test",
        ] {
            let config = Map::from_iter([("url".to_owned(), json!(bad))]);
            assert_eq!(nats_endpoint(&config), Err(NatsUrlError), "{bad}");
        }
    }

    /// The `RecordBroadcast` envelope as `orbit-nats` 47c0ccc0 serialized it: `type`, an
    /// untagged integer or string `id`, `at` and `data`.
    #[derive(serde::Serialize)]
    struct LegacyEnvelope {
        #[serde(rename = "type")]
        event_type: &'static str,
        id: Value,
        at: &'static str,
        data: Value,
    }

    fn legacy(event_type: &'static str, id: Value, data: Value) -> LegacyEnvelope {
        LegacyEnvelope {
            event_type,
            id,
            at: "2026-12-12T00:00:00+00:00",
            data,
        }
    }

    #[test]
    fn nats_task_notice_reads_data_first() {
        let event = legacy("task.updated", json!(99), json!({"task_id": 7}));
        assert_eq!(nats_task_notice(&event), Some(TasksInvalidation::Task(7)));
        let event = legacy("task_group.updated", json!(99), json!({"id": 5}));
        assert_eq!(nats_task_notice(&event), Some(TasksInvalidation::Task(5)));
        let event = legacy("tasks.updated", json!("x"), Value::Null);
        assert_eq!(nats_task_notice(&event), Some(TasksInvalidation::List));
    }

    #[test]
    fn nats_task_notice_falls_back_to_a_task_group_record_id_only() {
        for name in ["task_group.created", "task_group.updated"] {
            assert_eq!(
                nats_task_notice(&legacy(name, json!(12), json!({}))),
                Some(TasksInvalidation::Task(12)),
                "{name}"
            );
            for id in [json!(0), json!(-3), json!("12"), Value::Null] {
                assert_eq!(
                    nats_task_notice(&legacy(name, id.clone(), json!({}))),
                    None,
                    "{name} {id}"
                );
            }
        }
        for name in ["task.updated", "agent_thread.updated", "node.updated"] {
            assert_eq!(
                nats_task_notice(&legacy(name, json!(12), json!({}))),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn nats_helpers_take_borrowed_unsized_values() {
        let event = json!({"type": "task_group.created", "id": 4, "data": "{}"});
        let borrowed: &Value = &event;
        assert_eq!(nats_task_notice(borrowed), Some(TasksInvalidation::Task(4)));
        let map: &Map<String, Value> = event.as_object().unwrap();
        assert_eq!(nats_task_notice(map), Some(TasksInvalidation::Task(4)));
        let raw: &str = "not an envelope";
        assert_eq!(nats_task_notice(raw), None);
        assert_eq!(nats_realtime_event(raw), None);
        assert_eq!(nats_task_notice(&json!({"id": 4})), None);
    }

    #[test]
    fn nats_realtime_event_uses_the_existing_classifier() {
        for (name, expected) in [
            ("node.updated", Some(OrbitRealtimeEvent::FleetChanged)),
            ("instance.updated", Some(OrbitRealtimeEvent::FleetChanged)),
            (
                "deployment.finished",
                Some(OrbitRealtimeEvent::FleetChanged),
            ),
            (
                "conn.profile.updated",
                Some(OrbitRealtimeEvent::ProfileChanged),
            ),
            (
                "pull_request.invalidated",
                Some(OrbitRealtimeEvent::PullRequestsInvalidated),
            ),
            (
                "annotation.invalidated",
                Some(OrbitRealtimeEvent::AnnotationsInvalidated),
            ),
            ("annotation.created", None),
            ("annotations.invalidated", None),
            ("task.updated", None),
        ] {
            let event = legacy(name, json!(1), json!({}));
            assert_eq!(nats_realtime_event(&event), expected, "{name}");
            assert_eq!(
                nats_realtime_event(&event),
                orbit_realtime_event(name),
                "{name}"
            );
        }
    }

    /// Answers each realtime-auth request with the next `(status, body)` and records the request bodies.
    struct GrantHub(Mutex<Vec<(u16, Value)>>, Mutex<Vec<Value>>);

    impl HubTransport for GrantHub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            assert!(request.root);
            assert_eq!(
                (request.method, request.path.as_str()),
                (HubMethod::Post, "/realtime/auth")
            );
            self.1
                .lock()
                .unwrap()
                .push(serde_json::from_str(request.body.as_deref().unwrap()).unwrap());
            let (status, body) = self.0.lock().unwrap().remove(0);
            Box::pin(async move {
                Ok(HubResponse {
                    status,
                    body: body.to_string(),
                })
            })
        }
    }

    /// The grants and refusals in the monorepo's `contracts/realtime-auth.json`, which Orbit's tests assert
    /// against its replay provisioning, decode through the follower's own grant request.
    #[tokio::test]
    async fn grant_requests_decode_the_shared_realtime_auth_contract() {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let answers = [
            "replay_grant",
            "grant",
            "ticket_grant",
            "cursor_unavailable",
            "replay_unavailable",
        ]
        .map(|case| {
            (
                u16::try_from(contract[case]["status"].as_u64().unwrap()).unwrap(),
                contract[case]["answer"].clone(),
            )
        });
        let transport = GrantHub(Mutex::new(answers.to_vec()), Mutex::new(Vec::new()));

        let Ok(grant) = get_grant(&transport, Some(1), Some(41)).await else {
            panic!("the replay grant decodes");
        };
        let replay = grant.replay.expect("replay");
        let expected = &contract["replay_grant"]["answer"]["data"];
        assert_eq!(grant.token, expected["token"].as_str().unwrap());
        assert_eq!(grant.expires_at, expected["expires_at"].as_u64().unwrap());
        assert_eq!(
            json!({"stream": replay.stream, "subject": replay.subject,
                "inbox_prefix": replay.inbox_prefix, "after": replay.after}),
            expected["replay"]
        );

        let Ok(fleet) = get_grant(&transport, None, None).await else {
            panic!("the plain grant decodes");
        };
        assert!(fleet.replay.is_none() && fleet.token == "fixture-token");
        // A Hub beside a message bus adds a ticket for it.
        let Ok(ticketed) = get_grant(&transport, None, None).await else {
            panic!("the grant with a bus ticket decodes");
        };
        assert_eq!(ticketed.token, fleet.token);
        assert_eq!(ticketed.ticket().as_deref(), Some(&b"fixture-ticket"[..]));
        assert!(fleet.ticket().is_none());
        assert!(matches!(
            get_grant(&transport, Some(1), Some(41)).await,
            Err(GrantError::CursorUnavailable)
        ));
        assert!(matches!(
            get_grant(&transport, Some(1), Some(41)).await,
            Err(GrantError::Unavailable)
        ));

        let sent = transport.1.lock().unwrap();
        assert_eq!(
            sent[0], contract["replay_request"],
            "the request Orbit accepts"
        );
        assert_eq!(sent[1], json!({}));
    }

    /// Never sent: the follower only reads `invalidate` broadcasts in these tests.
    struct Offline;

    impl HubTransport for Offline {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            panic!("offline")
        }
    }

    /// Flushes `pending` and returns the app-wide notices it sent.
    fn flushed(pending: &mut Pending) -> Vec<OrbitRealtimeEvent> {
        let client = OrbitTasksClient::new(std::sync::Arc::new(Offline));
        let (events, mut rx) = broadcast::channel(16);
        pending.flush(&client, &events);
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    fn notice(value: Value) -> RecordNotice {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn annotation_invalidated_is_an_opaque_app_wide_notice() {
        for data in [
            json!({}),
            Value::Null,
            json!("{}"),
            json!({"project_id": 3, "annotation_id": 9}),
        ] {
            let mut pending = Pending::default();
            notice(json!({"type":"annotation.invalidated","id":null,"data":data}))
                .apply(&mut pending);
            assert!(pending.annotations_dirty, "{data}");
            assert!(pending.batch.is_none(), "no task invalidation for {data}");
            assert!(!pending.pull_requests_dirty && !pending.fleet_dirty && !pending.profile_dirty);
            assert!(pending.batch_at.is_some());
            assert_eq!(
                flushed(&mut pending),
                [OrbitRealtimeEvent::AnnotationsInvalidated]
            );
        }
        let mut pending = Pending::default();
        notice(json!({"type":"annotation.updated","id":4,"data":{}})).apply(&mut pending);
        assert!(!pending.annotations_dirty && pending.batch_at.is_none());
    }

    #[test]
    fn annotation_notices_in_one_batch_coalesce_into_one_refresh() {
        let mut pending = Pending::default();
        for _ in 0..5 {
            notice(json!({"type":"annotation.invalidated","id":1,"data":{}})).apply(&mut pending);
        }
        notice(json!({"type":"pull_request.invalidated","id":1,"data":{}})).apply(&mut pending);
        let deadline = pending.batch_at;
        notice(json!({"type":"annotation.invalidated","id":2,"data":{}})).apply(&mut pending);
        assert_eq!(
            pending.batch_at, deadline,
            "later notices keep the first deadline"
        );
        assert_eq!(
            flushed(&mut pending),
            [
                OrbitRealtimeEvent::PullRequestsInvalidated,
                OrbitRealtimeEvent::AnnotationsInvalidated
            ]
        );
        assert!(pending.batch_at.is_none() && !pending.annotations_dirty);
        assert!(
            flushed(&mut pending).is_empty(),
            "a flush sends each notice once"
        );
        notice(json!({"type":"annotation.invalidated","id":3,"data":{}})).apply(&mut pending);
        assert_eq!(
            flushed(&mut pending),
            [OrbitRealtimeEvent::AnnotationsInvalidated],
            "a notice after the flush starts a new batch"
        );
    }

    #[test]
    fn a_new_connection_or_lost_live_stream_recovers_annotations_with_a_full_read() {
        // Every (re)connect, including one after `realtime.cursor_unavailable` reset the replay
        // cursor, asks for an authoritative read, folded into any notices already pending.
        let mut pending = Pending::default();
        notice(json!({"type":"annotation.invalidated","id":1,"data":{}})).apply(&mut pending);
        pending.refresh_all();
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
        assert_eq!(
            flushed(&mut pending),
            [
                OrbitRealtimeEvent::FleetChanged,
                OrbitRealtimeEvent::ProfileChanged,
                OrbitRealtimeEvent::PullRequestsInvalidated,
                OrbitRealtimeEvent::AnnotationsInvalidated
            ]
        );

        // Polling without a live stream cannot hear notices, so each poll re-reads annotations.
        pending.poll(false);
        assert_eq!(
            flushed(&mut pending),
            [
                OrbitRealtimeEvent::ProfileChanged,
                OrbitRealtimeEvent::AnnotationsInvalidated
            ]
        );
        // A live stream delivers notices, so its poll leaves annotations alone.
        pending.poll(true);
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
        assert!(flushed(&mut pending).is_empty());
    }
}
