//! Live invalidations from the Orbit Hub over its message bus (`bus`), and a poll for as long as it
//! offers none that can be used.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use orbit_bus_client::proto::ticket::MAX_LEN as MAX_TICKET;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};

use super::client::{OrbitTasksClient, TasksErrorReason, TasksInvalidation};
use super::hub::{HubRequest, HubTransport};

mod bus;
#[cfg(test)]
mod bus_tests;

const BATCH: Duration = Duration::from_millis(250);
const HANDSHAKE: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(5);
const GRANT_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// How often the follower reads the whole list again.
pub const ORBIT_TASKS_REFRESH: Duration = Duration::from_secs(30);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

/// App-wide Orbit Hub realtime notice, delivered over Orbit's message bus, so Nodes, Instances, and
/// profiles stay fresh in the background without polling.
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

/// The invalidation a task event asks for, if any.
pub fn orbit_task_notice(event: &str, data: &Value) -> Option<TasksInvalidation> {
    if event == "tasks.updated" {
        return Some(TasksInvalidation::List);
    }
    let id = match event {
        "task.created" | "task.updated" | "task.deleted" => data.get("task_id"),
        "agent_thread.updated" => data.get("task_group_id"),
        "task_group.updated" | "task_group.created" => data.get("id"),
        _ => None,
    }?;
    let id = id.as_i64().filter(|id| *id > 0)?;
    Some(TasksInvalidation::Task(id))
}

/// A running follower. Dropping it stops the connection and the poll.
#[derive(Debug)]
pub struct TasksFollower {
    status: watch::Receiver<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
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
    let (access, access_rx) = watch::channel(0);
    let (refused_elsewhere, told) = watch::channel(None);
    let (admits, admitted) = watch::channel(0);
    let outlet_events = events.clone();
    let task = runtime.spawn(async move {
        let follower = Follower {
            transport: client.transport(),
            status: sender,
            outlet: Outlet::new(client, outlet_events, timing.poll),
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
    expires_at: u64,
    /// What lets this device on the bus.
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

/// Why the Hub gave nothing to follow with.
enum GrantError {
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

/// Asks the Hub where its bus is. None when it offers none.
async fn discover(transport: &dyn HubTransport) -> Result<Option<bus::Offer>, GrantError> {
    let config = get_config(transport).await?;
    let offered = match config.get("bus") {
        None | Some(Value::Null) => return Ok(None),
        Some(offered) => offered,
    };
    if config.get("auth_endpoint").and_then(Value::as_str) != Some("/api/v1/realtime/auth") {
        return Err(GrantError::NothingUsable);
    }
    bus::Offer::read(offered).map(Some).map_err(|why| {
        log::warn!("The Orbit Hub offers a message bus this client cannot use: {why}");
        GrantError::NothingUsable
    })
}

async fn get_grant(transport: &dyn HubTransport) -> Result<Grant, GrantError> {
    let response = transport
        .send(
            HubRequest::post("/realtime/auth")
                .at_root()
                .with_body(json!({}).to_string()),
        )
        .await
        .map_err(|_| GrantError::Unavailable)?;
    let value: Value = serde_json::from_str(&response.body).map_err(|_| GrantError::Unavailable)?;
    if let Some(reason) = device_refused(response.status, &value) {
        return Err(GrantError::Refused(reason));
    }
    if response.status != 200 {
        return Err(GrantError::Unavailable);
    }
    serde_json::from_value(value["data"].clone()).map_err(|_| GrantError::Unavailable)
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

    /// Asks every consumer for an authoritative read: on each new connection, and whenever
    /// notices were missed.
    fn refresh_all(&mut self) {
        self.enqueue(TasksInvalidation::List);
        self.enqueue_orbit_event(OrbitRealtimeEvent::FleetChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::PullRequestsInvalidated);
        self.enqueue_orbit_event(OrbitRealtimeEvent::AnnotationsInvalidated);
    }

    /// The periodic poll while no notice can arrive.
    fn poll(&mut self) {
        self.enqueue(TasksInvalidation::List);
        self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::AnnotationsInvalidated);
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

    /// Polls unless `live`: the bus tells of every change. Never returns, and loses nothing when it
    /// is dropped.
    async fn tend(&mut self, live: bool) {
        loop {
            tokio::select! {
                () = async {
                    match self.pending.batch_at {
                        Some(deadline) => sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => self.flush(),
                _ = self.poll.tick(), if !live => {
                    self.pending.poll();
                    self.flush();
                }
            }
        }
    }
}

/// What the Hub answered one that follows, or wants to follow, the bus.
enum Asked {
    /// The bus is where it was, and the connection there has a new ticket.
    Renewed { renew_at: Instant },
    /// The bus is new, or somewhere else.
    Bus {
        offer: bus::Offer,
        ticket: Vec<u8>,
        renew_at: Instant,
    },
    /// The Hub offers no bus.
    Unoffered,
}

/// Asks where the Hub's bus is, and for a ticket when there is one. `session` is the one that goes on
/// when the bus did not move.
async fn ask(
    transport: Arc<dyn HubTransport>,
    session: Option<(bus::Offer, orbit_bus_client::Client)>,
    timing: Timing,
) -> Result<Asked, GrantError> {
    let asked = async {
        let Some(offer) = discover(&*transport).await? else {
            return Ok(None);
        };
        let grant = get_grant(&*transport).await?;
        Ok(Some((offer, grant)))
    };
    let asked = timeout(timing.handshake, asked).await;
    let Some((offer, grant)) = asked.unwrap_or(Err(GrantError::Unavailable))? else {
        return Ok(Asked::Unoffered);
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
    access: watch::Receiver<u64>,
    told: watch::Receiver<Option<(u64, TasksErrorReason)>>,
    admits: watch::Sender<u64>,
    on_refused: OnRefused,
    timing: Timing,
}

impl Follower {
    async fn run(mut self) {
        let (told, access) = (self.told.clone(), self.access.clone());
        loop {
            let refused = tokio::select! {
                biased;
                (attempt, reason) = refused_elsewhere(told.clone(), &access) => {
                    // Unless access was refreshed just now.
                    (*self.access.borrow_and_update() == attempt).then_some(reason)
                }
                reason = self.follow() => Some(reason),
            };
            if let Some(reason) = refused {
                self.wait_for_access(reason).await;
            }
        }
    }

    /// Follows the Hub's bus until the Hub refuses this device. A bus that is not offered, or cannot be
    /// used, is asked for again. Once the Hub leaves the bus it is asked where to go on. Dropped, it
    /// leaves the Hub and the bus.
    async fn follow(&mut self) -> TasksErrorReason {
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
                    if matches!(answer, Ok(_) | Err(GrantError::NothingUsable)) {
                        self.is_admitted();
                    }
                    match answer {
                        Ok(Asked::Unoffered) => {
                            let since = *unoffered.get_or_insert_with(Instant::now);
                            if !live || since.elapsed() >= self.timing.unoffered {
                                link = None;
                                if live {
                                    live = false;
                                    self.lost();
                                } else {
                                    self.status.send_replace(TasksLiveStatus::Polling);
                                }
                            }
                            ask_at = backoff.again();
                        }
                        Err(GrantError::Refused(reason)) => return reason,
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
                        Err(GrantError::Unavailable | GrantError::NothingUsable) => {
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
                () = self.outlet.tend(live) => {}
            }
        }
    }

    /// No notice can arrive any more: the poll begins.
    fn lost(&mut self) {
        self.status.send_replace(TasksLiveStatus::Polling);
        self.outlet.poll.reset();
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

    #[test]
    fn events_are_sorted_into_app_wide_notices() {
        use OrbitRealtimeEvent::{
            AnnotationsInvalidated, FleetChanged, ProfileChanged, PullRequestsInvalidated,
        };
        for (name, expected) in [
            ("node.updated", Some(FleetChanged)),
            ("instance.updated", Some(FleetChanged)),
            ("deployment.finished", Some(FleetChanged)),
            ("conn.profile.updated", Some(ProfileChanged)),
            ("pull_request.invalidated", Some(PullRequestsInvalidated)),
            ("annotation.invalidated", Some(AnnotationsInvalidated)),
            ("annotation.created", None),
            ("annotations.invalidated", None),
            ("task.updated", None),
        ] {
            assert_eq!(orbit_realtime_event(name), expected, "{name}");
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
    /// against its own answers, decode through the follower's own grant request. What a grant still has for
    /// NATS is ignored.
    #[tokio::test]
    async fn grant_requests_decode_the_shared_realtime_auth_contract() {
        let contract: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let cases = [
            "ticket_grant",
            "bus_only_grant",
            "grant",
            "identity_unknown",
            "access_required",
            "cursor_unavailable",
            "replay_unavailable",
        ];
        let answers = cases.map(|case| {
            (
                u16::try_from(contract[case]["status"].as_u64().unwrap()).unwrap(),
                contract[case]["answer"].clone(),
            )
        });
        let transport = GrantHub(Mutex::new(answers.to_vec()), Mutex::new(Vec::new()));

        for (case, ticket) in [
            ("ticket_grant", Some(&b"fixture-ticket"[..])),
            ("bus_only_grant", Some(&b"fixture-ticket"[..])),
            // Without a ticket there is nothing to follow with.
            ("grant", None),
        ] {
            let Ok(grant) = get_grant(&transport).await else {
                panic!("{case} decodes");
            };
            let expected = &contract[case]["answer"]["data"]["expires_at"];
            assert_eq!(Some(grant.expires_at), expected.as_u64(), "{case}");
            assert_eq!(grant.ticket().as_deref(), ticket, "{case}");
        }
        for (case, expected) in [
            ("identity_unknown", TasksErrorReason::NotANode),
            ("access_required", TasksErrorReason::AccessRequired),
        ] {
            let Err(GrantError::Refused(reason)) = get_grant(&transport).await else {
                panic!("{case} refuses this device");
            };
            assert_eq!(reason, expected, "{case}");
        }
        // This client asks for no replay, so what the Hub says of one is a failure like any other.
        for case in ["cursor_unavailable", "replay_unavailable"] {
            let answer = get_grant(&transport).await;
            assert!(matches!(answer, Err(GrantError::Unavailable)), "{case}");
        }

        assert_eq!(*transport.1.lock().unwrap(), vec![json!({}); cases.len()]);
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

    fn notice(value: Value) -> bus::Notice {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn annotation_invalidated_is_an_opaque_app_wide_notice() {
        for id in [Value::Null, json!(9)] {
            let mut pending = Pending::default();
            notice(json!({"type":"annotation.invalidated","id":id})).apply(&mut pending);
            assert!(pending.annotations_dirty, "{id}");
            assert!(pending.batch.is_none(), "no task invalidation for {id}");
            assert!(!pending.pull_requests_dirty && !pending.fleet_dirty && !pending.profile_dirty);
            assert!(pending.batch_at.is_some());
            assert_eq!(
                flushed(&mut pending),
                [OrbitRealtimeEvent::AnnotationsInvalidated]
            );
        }
        let mut pending = Pending::default();
        notice(json!({"type":"annotation.updated","id":4})).apply(&mut pending);
        assert!(!pending.annotations_dirty && pending.batch_at.is_none());
    }

    #[test]
    fn annotation_notices_in_one_batch_coalesce_into_one_refresh() {
        let mut pending = Pending::default();
        for _ in 0..5 {
            notice(json!({"type":"annotation.invalidated","id":1})).apply(&mut pending);
        }
        notice(json!({"type":"pull_request.invalidated","id":1})).apply(&mut pending);
        let deadline = pending.batch_at;
        notice(json!({"type":"annotation.invalidated","id":2})).apply(&mut pending);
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
        notice(json!({"type":"annotation.invalidated","id":3})).apply(&mut pending);
        assert_eq!(
            flushed(&mut pending),
            [OrbitRealtimeEvent::AnnotationsInvalidated],
            "a notice after the flush starts a new batch"
        );
    }

    #[test]
    fn a_new_connection_or_lost_live_stream_recovers_annotations_with_a_full_read() {
        // Every (re)connect asks for an authoritative read, folded into any notices already pending.
        let mut pending = Pending::default();
        notice(json!({"type":"annotation.invalidated","id":1})).apply(&mut pending);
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
        pending.poll();
        assert_eq!(pending.batch, Some(TasksInvalidation::List));
        assert_eq!(
            flushed(&mut pending),
            [
                OrbitRealtimeEvent::ProfileChanged,
                OrbitRealtimeEvent::AnnotationsInvalidated
            ]
        );
    }
}
