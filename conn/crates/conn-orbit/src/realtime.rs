//! Orbit's live notices over its message bus.
//!
//! `GET /api/v1/realtime` says where the bus is and `POST /api/v1/realtime/auth` answers the ticket that lets the app in.
//! A notice says only that something changed: the app reads what over HTTP. The bus keeps nothing, so after every gap
//! the follower asks for all of it again.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use orbit_bus_client::client::{Delivery, Event, Status};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::proto::control::HubPresence;
use orbit_bus_client::proto::{Endpoint, code};
use orbit_bus_client::{Client, Config, Credentials, Error};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};

use super::client::{OrbitTasksClient, TasksInvalidation};
use super::hub::{HubRequest, HubTransport};

const BATCH: Duration = Duration::from_millis(250);
/// How long the Hub may take to answer.
const ANSWER: Duration = Duration::from_secs(15);
/// The longest a ticket counts.
const TICKET_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// How many notices wait for the batch.
const HEARD: usize = 64;

/// How long the follower waits on the bus. Tests shorten it.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// The pause between two looks at a bus that is away.
    retry: Duration,
    /// How long before its end a ticket is replaced.
    refresh_early: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            retry: Duration::from_secs(5),
            refresh_early: Duration::from_secs(30),
        }
    }
}

/// How often the follower reads the whole list again.
pub const ORBIT_TASKS_REFRESH: Duration = Duration::from_secs(30);

/// Whether notices arrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

/// App-wide Orbit Hub notice, so that Nodes, Instances and profiles stay fresh in the background without polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrbitRealtimeEvent {
    /// A Node or Instance was created, updated, woken, stopped, deployed, or removed.
    FleetChanged,
    /// Re-read the bound profile after a notice, or a poll without the bus.
    ProfileChanged,
    /// Orbit Hub updated the fleet-wide pull request projection.
    PullRequestsInvalidated,
    /// Orbit Hub committed an annotation change somewhere in the fleet, or the follower may
    /// have missed one. The notice is opaque: re-read `GET /api/v1/annotations` with the
    /// stored annotation cursor, and read the full list when Hub answers
    /// `full_refresh_required`.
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

/// What the Hub publishes for people's apps.
#[derive(Debug, Deserialize)]
struct Notice {
    #[serde(rename = "type")]
    kind: String,
    /// The record; null when only one profile may know which one it is.
    #[serde(default)]
    id: Value,
    /// The task the record belongs to.
    #[serde(default)]
    task_id: Value,
}

impl Notice {
    /// What to read again about tasks, if anything.
    fn task(&self) -> Option<TasksInvalidation> {
        let number = |value: &Value| value.as_i64().filter(|id| *id > 0);
        let id = match self.kind.as_str() {
            "tasks.updated" => return Some(TasksInvalidation::List),
            "task.created" | "task.updated" | "task.deleted" => {
                number(&self.task_id).or_else(|| number(&self.id))
            }
            "agent_thread.updated" => number(&self.task_id),
            "task_group.created" | "task_group.updated" => number(&self.id),
            _ => None,
        };
        id.map(TasksInvalidation::Task)
    }
}

/// A running follower. Dropping it leaves the bus and stops the poll.
#[derive(Debug)]
pub struct TasksFollower {
    status: watch::Receiver<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    reconnect: Arc<Notify>,
    task: JoinHandle<()>,
}

impl TasksFollower {
    /// The current status, and changes to it.
    pub fn status(&self) -> watch::Receiver<TasksLiveStatus> {
        self.status.clone()
    }

    /// Subscribes to the app-wide notices, such as `FleetChanged` and `ProfileChanged`.
    pub fn subscribe_events(&self) -> broadcast::Receiver<OrbitRealtimeEvent> {
        self.events.subscribe()
    }

    /// Asks a Hub that refused the app again. Without this the follower never does: call it when the app's access or
    /// identity was refreshed.
    pub fn reconnect(&self) {
        self.reconnect.notify_waiters();
    }
}

impl Drop for TasksFollower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts one follower for tasks, the fleet and the caller's bound profile.
pub fn follow_orbit_tasks(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
) -> TasksFollower {
    follow_at(runtime, client, Pace::default())
}

fn follow_at(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    pace: Pace,
) -> TasksFollower {
    let (sender, status) = watch::channel(TasksLiveStatus::Connecting);
    let (events, _) = broadcast::channel(64);
    let (heard, inbox) = mpsc::channel(HEARD);
    let reconnect = Arc::new(Notify::new());
    let listener = Listener {
        transport: client.transport(),
        status: sender,
        heard,
        pace,
        reconnect: Arc::clone(&reconnect),
    };
    let deliver = deliver(client, events.clone(), status.clone(), inbox);
    let task = runtime.spawn(async move {
        tokio::join!(listener.run(), deliver);
    });
    TasksFollower {
        status,
        events,
        reconnect,
        task,
    }
}

/// Where the bus is.
#[derive(Debug, PartialEq, Eq, Deserialize)]
struct Bus {
    /// Empty when the Hub has no bus.
    endpoints: Vec<Endpoint>,
    /// The Fleet Root CA certificate, the only one the bus is checked against.
    root: String,
    subject: String,
    /// Where the ticket comes from. The app asks only the path it knows.
    auth_endpoint: String,
}

/// The Hub's answer to a request for a ticket.
#[derive(Deserialize)]
struct Grant {
    ticket: String,
    expires_at: u64,
}

impl Grant {
    /// The ticket, and when to replace it.
    fn read(&self, early: Duration) -> Option<(Vec<u8>, Instant)> {
        let ticket = URL_SAFE_NO_PAD.decode(&self.ticket).ok()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let left = Duration::from_secs(self.expires_at)
            .saturating_sub(now)
            .min(TICKET_LIFETIME);
        // With a clock far ahead of the Hub's, a ticket looks old at once. That must not ask for one after another.
        let wait = left.saturating_sub(early).max(early);
        Some((ticket, Instant::now() + wait))
    }
}

/// What came from the bus.
#[derive(Debug)]
enum Heard {
    Notice(Notice),
    /// Notices may be missing: everything has to be read again.
    Gap,
}

/// Whether the bus turned the app away with its ticket. A new one can help: the machine may have another identity since.
fn refuses_ticket(status: &Status) -> bool {
    let code = status.last_error.as_ref().and_then(Error::code);
    status.connected.is_none()
        && matches!(
            code,
            Some(
                code::TICKET_EXPIRED
                    | code::TICKET_INVALID
                    | code::UNKNOWN_PRINCIPAL
                    | code::REVOKED
            )
        )
}

/// Why the Hub gave nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoAnswer {
    /// The app has no access. Asking again does not change that.
    Denied,
    /// The Hub is away, starts, or answers something else.
    NotNow,
}

/// Keeps the app on the bus and hands on what it hears.
struct Listener {
    transport: Arc<dyn HubTransport>,
    status: watch::Sender<TasksLiveStatus>,
    heard: mpsc::Sender<Heard>,
    pace: Pace,
    reconnect: Arc<Notify>,
}

impl Listener {
    async fn run(self) {
        loop {
            let listened = self.listen().await;
            let reconnect = self.reconnect.notified();
            self.set_status(TasksLiveStatus::Polling);
            match listened {
                Err(NoAnswer::Denied) => reconnect.await,
                _ => sleep(self.pace.retry).await,
            }
        }
    }

    /// Asks where the bus is and for a ticket, and follows it for as long as that helps.
    async fn listen(&self) -> Result<(), NoAnswer> {
        let bus = self.get_config().await?;
        if !bus.endpoints.is_empty() {
            let (ticket, refresh_at) = self.get_grant().await?;
            self.follow(&bus, ticket, refresh_at).await?;
        }
        Ok(())
    }

    /// The `data` of the Hub's answer.
    async fn read<T: DeserializeOwned>(&self, request: HubRequest) -> Result<T, NoAnswer> {
        #[derive(Deserialize)]
        struct Answer<T> {
            data: T,
        }
        let sent = timeout(ANSWER, self.transport.send(request));
        let Ok(Ok(response)) = sent.await else {
            return Err(NoAnswer::NotNow);
        };
        match response.status {
            200 => serde_json::from_str(&response.body)
                .map(|answer: Answer<T>| answer.data)
                .map_err(|_| NoAnswer::NotNow),
            401 | 403 => Err(NoAnswer::Denied),
            _ => Err(NoAnswer::NotNow),
        }
    }

    async fn get_config(&self) -> Result<Bus, NoAnswer> {
        let bus: Bus = self.read(HubRequest::get("/realtime").at_root()).await?;
        if bus.auth_endpoint == "/api/v1/realtime/auth" {
            Ok(bus)
        } else {
            Err(NoAnswer::NotNow)
        }
    }

    async fn get_grant(&self) -> Result<(Vec<u8>, Instant), NoAnswer> {
        let request = HubRequest::post("/realtime/auth").at_root();
        let grant: Grant = self.read(request).await?;
        grant.read(self.pace.refresh_early).ok_or(NoAnswer::NotNow)
    }

    fn set_status(&self, next: TasksLiveStatus) {
        self.status
            .send_if_modified(|status| std::mem::replace(status, next) != next);
    }

    async fn hand_on(&self, heard: Heard) {
        // The receiver lives as long as `self`: one task runs both.
        let _ = self.heard.send(heard).await;
    }

    /// Follows `bus` until it moved, refuses the subscription, or the Hub refuses the app. The client connects again on its
    /// own.
    async fn follow(
        &self,
        bus: &Bus,
        ticket: Vec<u8>,
        refresh_at: Instant,
    ) -> Result<(), NoAnswer> {
        let started = Client::start(Config {
            endpoints: bus.endpoints.clone(),
            root: bus.root.clone(),
            credentials: Credentials::Ticket(ticket),
            tuning: Tuning::default(),
        });
        let client = match started {
            Ok(client) => client,
            Err(error) => {
                log::warn!("Orbit's bus cannot be used: {error}");
                return Ok(());
            }
        };
        tokio::select! {
            heard = self.hear(&client, &bus.subject) => heard,
            () = self.watch_connection(&client) => Ok(()),
            kept = self.keep(&client, bus, refresh_at) => kept,
        }
    }

    /// Hands on the notices, and each gap in them. Ends when the bus refuses the subscription, or the Hub the app.
    async fn hear(&self, client: &Client, subject: &str) -> Result<(), NoAnswer> {
        let Ok(mut notices) = client.subscribe(subject).await else {
            return Ok(());
        };
        let mut hub = client.hub();
        self.caught_up(client).await?;
        loop {
            tokio::select! {
                event = notices.next() => match event {
                    Ok(Event::Item(Delivery::Message { payload, .. })) => {
                        if let Ok(notice) = serde_json::from_slice(&payload) {
                            self.hand_on(Heard::Notice(notice)).await;
                        }
                    }
                    Ok(Event::Item(Delivery::Missed(_))) => self.gap().await?,
                    Ok(Event::Interrupted) => self.caught_up(client).await?,
                    Ok(Event::Current) => {}
                    Err(_) => return Ok(()),
                },
                // What the Hub had to say while it was away is lost. When this app was away itself, the subscription
                // says so once it is open again.
                Ok(()) = hub.changed() => {
                    let online = *hub.borrow_and_update() != HubPresence::Offline;
                    let live = *self.status.borrow() == TasksLiveStatus::Live;
                    if online && live {
                        self.gap().await?;
                    }
                }
            }
        }
    }

    /// The subscription is open, and nothing before it was heard.
    async fn caught_up(&self, client: &Client) -> Result<(), NoAnswer> {
        // It may be lost again already. Then the next one counts.
        if client.status().borrow().connected.is_some() {
            self.set_status(TasksLiveStatus::Live);
            self.gap().await?;
        }
        Ok(())
    }

    /// Everything has to be read again, once the Hub answers: one that starts is on the bus well before that, and what it
    /// says meanwhile waits here. An app that it refuses has nothing to read.
    async fn gap(&self) -> Result<(), NoAnswer> {
        while let Err(why) = self.get_config().await {
            if why == NoAnswer::Denied {
                return Err(why);
            }
            sleep(self.pace.retry).await;
        }
        self.hand_on(Heard::Gap).await;
        Ok(())
    }

    /// Shows that the app polls while it has no connection.
    async fn watch_connection(&self, client: &Client) {
        let mut status = client.status();
        while status.changed().await.is_ok() {
            if status.borrow_and_update().connected.is_none() {
                self.set_status(TasksLiveStatus::Polling);
            }
        }
    }

    /// Replaces the ticket before it ends, or when the bus refuses it. Ends when the bus moved, or the Hub refuses the app.
    async fn keep(
        &self,
        client: &Client,
        bus: &Bus,
        mut refresh_at: Instant,
    ) -> Result<(), NoAnswer> {
        let mut look_at = Instant::now();
        loop {
            tokio::select! {
                () = sleep_until(refresh_at) => {}
                () = async {
                    sleep_until(look_at).await;
                    self.trouble(client).await;
                } => {}
            }
            match self.get_config().await {
                Ok(now) if now != *bus => return Ok(()),
                Err(NoAnswer::Denied) => return Err(NoAnswer::Denied),
                Ok(_) | Err(NoAnswer::NotNow) => {}
            }
            let refused = refuses_ticket(&client.status().borrow());
            if refused || Instant::now() >= refresh_at {
                refresh_at = self.refresh(client).await?;
            }
            look_at = Instant::now() + self.pace.retry;
        }
    }

    /// Waits until the bus refuses the ticket, or the Hub is not on the bus for a while. It never is while the bus itself
    /// is away, and it is on another one when the bus moved.
    async fn trouble(&self, client: &Client) {
        let mut hub = client.hub();
        let mut status = client.status();
        loop {
            let _ = hub.wait_for(|hub| *hub == HubPresence::Offline).await;
            tokio::select! {
                _ = hub.wait_for(|hub| *hub != HubPresence::Offline) => {}
                _ = status.wait_for(refuses_ticket) => return,
                () = sleep(self.pace.retry) => return,
            }
        }
    }

    /// Gives the client a new ticket and answers when to do so again.
    async fn refresh(&self, client: &Client) -> Result<Instant, NoAnswer> {
        match self.get_grant().await {
            Ok((ticket, refresh_at)) => {
                // Without a connection this waits for one. The next connection uses the ticket either way.
                let refreshed = timeout(self.pace.retry, client.refresh_ticket(ticket)).await;
                if !matches!(refreshed, Ok(Err(Error::Refused(_)))) {
                    return Ok(refresh_at);
                }
            }
            Err(NoAnswer::Denied) => return Err(NoAnswer::Denied),
            Err(NoAnswer::NotNow) => {}
        }
        Ok(Instant::now() + self.pace.retry)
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
    fn hear(&mut self, heard: &Heard) {
        match heard {
            Heard::Gap => self.refresh_all(),
            Heard::Notice(notice) => {
                if let Some(task) = notice.task() {
                    self.enqueue(task);
                }
                if let Some(event) = orbit_realtime_event(&notice.kind) {
                    self.enqueue_orbit_event(event);
                }
            }
        }
    }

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

    /// Asks every consumer for an authoritative read: after the first connect and after each gap.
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

/// Batches what was heard, and polls.
async fn deliver(
    client: OrbitTasksClient,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    status: watch::Receiver<TasksLiveStatus>,
    mut heard: mpsc::Receiver<Heard>,
) {
    let mut pending = Pending::default();
    let mut poll =
        tokio::time::interval_at(Instant::now() + ORBIT_TASKS_REFRESH, ORBIT_TASKS_REFRESH);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let batch_at = pending.batch_at;
        tokio::select! {
            Some(heard) = heard.recv() => pending.hear(&heard),
            () = async {
                match batch_at {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => pending.flush(&client, &events),
            _ = poll.tick() => {
                let live = *status.borrow() == TasksLiveStatus::Live;
                pending.poll(live);
                pending.flush(&client, &events);
            }
        }
    }
}

#[cfg(test)]
mod bus_tests;

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::hub::{BoxFuture, HubError, HubMethod, HubResponse};

    fn notice(value: Value) -> Notice {
        serde_json::from_value(value).unwrap()
    }

    fn heard(pending: &mut Pending, value: Value) {
        pending.hear(&Heard::Notice(notice(value)));
    }

    /// Never asked: `flush` only broadcasts.
    struct Offline;

    impl HubTransport for Offline {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            panic!("offline")
        }
    }

    /// Flushes `pending` and returns the app-wide notices it sent.
    fn flushed(pending: &mut Pending) -> Vec<OrbitRealtimeEvent> {
        let client = OrbitTasksClient::new(Arc::new(Offline));
        let (events, mut rx) = broadcast::channel(16);
        pending.flush(&client, &events);
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    }

    pub(super) const EVERYTHING: [OrbitRealtimeEvent; 4] = [
        OrbitRealtimeEvent::FleetChanged,
        OrbitRealtimeEvent::ProfileChanged,
        OrbitRealtimeEvent::PullRequestsInvalidated,
        OrbitRealtimeEvent::AnnotationsInvalidated,
    ];

    /// Answers the two realtime routes from the shared contract.
    struct Contract(Value);

    impl HubTransport for Contract {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            assert!(request.root && request.body.is_none());
            let case = match (request.method, request.path.as_str()) {
                (HubMethod::Get, "/realtime") => &self.0["config"],
                (HubMethod::Post, "/realtime/auth") => &self.0["grant"],
                other => panic!("unexpected call {other:?}"),
            };
            let answer = HubResponse {
                status: case["status"].as_u64().unwrap().try_into().unwrap(),
                body: case["answer"].to_string(),
            };
            Box::pin(async move { Ok(answer) })
        }
    }

    fn listener(hub: impl HubTransport + 'static) -> (Listener, mpsc::Receiver<Heard>) {
        let (heard, inbox) = mpsc::channel(HEARD);
        let listener = Listener {
            transport: Arc::new(hub),
            status: watch::Sender::new(TasksLiveStatus::Connecting),
            heard,
            pace: Pace::default(),
            reconnect: Arc::default(),
        };
        (listener, inbox)
    }

    /// The answers and notices in `contracts/realtime-auth.json`, which Orbit's tests hold the Hub to.
    #[tokio::test]
    async fn grant_requests_decode_the_shared_realtime_auth_contract() {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let (listener, _heard) = listener(Contract(contract.clone()));

        let bus = listener.get_config().await.unwrap();
        assert_eq!(bus.endpoints, ["quic://10.6.0.1:4470".parse().unwrap()]);
        assert!(bus.root.starts_with("-----BEGIN CERTIFICATE-----"));
        assert_eq!(bus.subject, "conn.events");
        let (ticket, _) = listener.get_grant().await.unwrap();
        assert_eq!(ticket, b"fixture-ticket");

        let mut pending = Pending::default();
        for value in contract["notices"].as_array().unwrap() {
            heard(&mut pending, value.clone());
        }
        assert_eq!(pending.batch, Some(TasksInvalidation::Task(7)));
        assert_eq!(flushed(&mut pending), EVERYTHING[..2]);
    }

    #[test]
    fn a_notice_names_the_task_to_read_again() {
        let task = |id| Some(TasksInvalidation::Task(id));
        for (value, expected) in [
            (
                json!({"type": "tasks.updated", "id": null}),
                Some(TasksInvalidation::List),
            ),
            (
                json!({"type": "task.created", "id": 9, "task_id": 7}),
                task(7),
            ),
            (json!({"type": "task.updated", "id": 7}), task(7)),
            (json!({"type": "task.deleted", "id": 7}), task(7)),
            (
                json!({"type": "agent_thread.updated", "id": "t1", "task_id": 5}),
                task(5),
            ),
            // A thread's own id is no task.
            (json!({"type": "agent_thread.updated", "id": 5}), None),
            (json!({"type": "task_group.created", "id": 12}), task(12)),
            (json!({"type": "task_group.updated", "id": 12}), task(12)),
            (json!({"type": "task_group.updated", "id": 0}), None),
            (json!({"type": "task_group.updated", "id": "12"}), None),
            (json!({"type": "task.updated", "id": -3}), None),
            (json!({"type": "node.updated", "id": 5, "task_id": 5}), None),
        ] {
            assert_eq!(notice(value.clone()).task(), expected, "{value}");
        }
    }

    #[test]
    fn an_event_type_names_the_app_wide_notice() {
        use OrbitRealtimeEvent::{
            AnnotationsInvalidated, FleetChanged, ProfileChanged, PullRequestsInvalidated,
        };
        for (kind, expected) in [
            ("node.updated", Some(FleetChanged)),
            ("instance.updated", Some(FleetChanged)),
            ("conn.environment.updated", Some(FleetChanged)),
            ("deployment.finished", Some(FleetChanged)),
            ("conn.profile.updated", Some(ProfileChanged)),
            ("profile.updated", Some(ProfileChanged)),
            ("pull_request.invalidated", Some(PullRequestsInvalidated)),
            ("annotation.invalidated", Some(AnnotationsInvalidated)),
            ("annotation.created", None),
            ("annotations.invalidated", None),
            ("task.updated", None),
        ] {
            assert_eq!(orbit_realtime_event(kind), expected, "{kind}");
        }
    }

    #[test]
    fn notices_in_one_batch_coalesce_and_keep_its_deadline() {
        let mut pending = Pending::default();
        for id in 0..5 {
            heard(
                &mut pending,
                json!({"type": "annotation.invalidated", "id": id}),
            );
        }
        let deadline = pending.batch_at;
        assert!(deadline.is_some() && pending.batch.is_none());
        heard(
            &mut pending,
            json!({"type": "pull_request.invalidated", "id": 1}),
        );
        assert_eq!(pending.batch_at, deadline);
        assert_eq!(flushed(&mut pending), EVERYTHING[2..]);
        assert!(pending.batch_at.is_none() && flushed(&mut pending).is_empty());

        heard(&mut pending, json!({"type": "task.updated", "id": 1}));
        heard(&mut pending, json!({"type": "task.updated", "id": 1}));
        assert_eq!(pending.batch, Some(TasksInvalidation::Task(1)));
        heard(&mut pending, json!({"type": "task.updated", "id": 2}));
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
    }

    #[test]
    fn a_gap_reads_everything_and_a_poll_what_no_notice_can_tell() {
        let mut pending = Pending::default();
        heard(
            &mut pending,
            json!({"type": "annotation.invalidated", "id": 1}),
        );
        pending.hear(&Heard::Gap);
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
        assert_eq!(flushed(&mut pending), EVERYTHING);

        pending.poll(false);
        assert_eq!(
            flushed(&mut pending),
            [
                OrbitRealtimeEvent::ProfileChanged,
                OrbitRealtimeEvent::AnnotationsInvalidated
            ]
        );
        pending.poll(true);
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
        assert!(flushed(&mut pending).is_empty());
    }

    #[test]
    fn a_ticket_is_replaced_early_but_never_at_once() {
        let early = Pace::default().refresh_early;
        let wait = |expires_at| {
            let ticket = "dA".to_owned();
            let (_, at) = Grant { ticket, expires_at }.read(early).unwrap();
            at.saturating_duration_since(Instant::now())
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let usual = wait(now + 900);
        assert!(usual > early * 28 && usual <= early * 29, "{usual:?}");
        assert!(wait(u64::MAX) <= early * 29);
        assert!(wait(0) > early / 2);
        let malformed = Grant {
            ticket: "not base64!".to_owned(),
            expires_at: now + 900,
        };
        assert!(malformed.read(early).is_none());
    }
}
