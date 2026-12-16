//! Follows Conn's sidecar stream and forwards its observations to the Gateway.

mod http;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use async_nats::jetstream;
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use orbit_proto::conn::{self, Event, Inventory, Observation, ReceiptFile, RunReceipt};
use orbit_proto::rpc::{TaskMetrics, TaskMetricsReply, TaskTurn, TaskTurnReply};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task::JoinSet;

pub use http::Session;
use http::WaitEnd;

/// Records the NATS connection for [`Relay::follow`]: its generation advances on every change, so a reconnect
/// that raced a request is seen.
pub fn set_connected(state: &watch::Sender<(u64, bool)>, connected: bool) {
    state.send_if_modified(|(generation, now)| {
        if *now == connected {
            return false;
        }
        *now = connected;
        *generation += 1;
        true
    });
}

const RETRY: Duration = Duration::from_secs(2);
const SEEN_EVENTS: usize = 4096;
/// Ended runs remembered across threads until their thread's work settles.
const ENDED_RUNS: usize = 1024;
/// Receipts read when one thread's work settles, at most: its newest ended runs.
const SETTLED_RECEIPTS: usize = 16;
/// Settle waits one Instance's stream holds open at once, at most: one per thread.
const MAX_WAITS: usize = 64;
/// Threads whose answered end event is remembered, at most.
const ANSWERED: usize = 1024;
const MAX_SNAPSHOT_EVENTS: usize = 16_384;
pub const MAX_RECEIPT_BYTES: usize = 128 * 1024;

/// Agent-local access to a task Instance.
pub trait Instances: Send + Sync + 'static {
    fn session(
        &self,
        instance: u64,
        access: Access,
    ) -> impl Future<Output = Result<Session, String>> + Send;
    fn receipt(&self, instance: u64, run_id: &str) -> impl Future<Output = ReceiptFile> + Send;
}

#[derive(Clone, Copy)]
pub enum Access {
    Observe,
    Prompt,
}

pub struct Relay<I> {
    instances: I,
    http: reqwest::Client,
    workspace: &'static str,
}

impl<I: Instances> Relay<I> {
    pub fn new(instances: I, workspace: &'static str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            instances,
            workspace,
            http: orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(45))
                .build()?,
        })
    }

    /// Sends the prompt and returns when Conn accepts it.
    pub async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        // The Gateway call expires before the NATS reply permission does.
        tokio::time::timeout(Duration::from_secs(45), async {
            let session = self
                .instances
                .session(call.instance_id, Access::Prompt)
                .await?;
            session.turn(&self.http, self.workspace, call).await
        })
        .await
        .map_err(|_| "conn.timed_out: Conn did not acknowledge the prompt")?
    }

    /// Pulls thread metrics with a read-only sidecar session.
    pub async fn task_metrics(&self, call: TaskMetrics) -> Result<TaskMetricsReply, String> {
        if !file_id(&call.thread_id) {
            return Err("conn.invalid_thread: the thread ID is invalid".into());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        let session = tokio::time::timeout_at(
            deadline,
            self.instances.session(call.instance_id, Access::Observe),
        )
        .await
        .map_err(|_| "conn.timed_out: Conn did not issue a metrics session")??;
        Ok(session
            .metrics(
                &self.http,
                &call.thread_id,
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await)
    }

    /// Reconcile the Gateway's complete inventory on startup, invalidation and NATS reconnect.
    pub async fn follow(
        self: Arc<Self>,
        client: async_nats::Client,
        prefix: &str,
        node: &str,
        mut connection: watch::Receiver<(u64, bool)>,
    ) -> anyhow::Result<()> {
        let subject = conn::inventory_subject(prefix, node);
        let mut changes = client.subscribe(conn::inventory_changed(prefix)).await?;
        let publisher = Publisher {
            js: jetstream::new(client.clone()),
            subject: conn::observation_subject(prefix, node),
            connection: connection.clone(),
        };
        let mut workers = JoinSet::new();
        let mut active = HashMap::new();
        loop {
            connection.wait_for(|(_, online)| *online).await?;
            let get_inventory = async {
                client.flush().await?;
                let answer = client.request(subject.clone(), Default::default()).await?;
                serde_json::from_slice::<Inventory>(&answer.payload).context("read Conn inventory")
            };
            let inventory = tokio::select! {
                // A request sent on the old connection can time out after the next one is up.
                biased;
                change = connection.changed() => { change?; continue; }
                inventory = get_inventory => inventory,
            };
            match inventory {
                Ok(inventory) => {
                    let wanted: HashSet<_> = inventory.instances.into_iter().collect();
                    active.retain(|id, worker: &mut tokio::task::AbortHandle| {
                        if wanted.contains(id) && !worker.is_finished() {
                            return true;
                        }
                        worker.abort();
                        false
                    });
                    for id in wanted {
                        active.entry(id).or_insert_with(|| {
                            let relay = self.clone();
                            let publisher = publisher.clone();
                            workers.spawn(async move { relay.relay_instance(id, &publisher).await })
                        });
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Conn inventory unavailable");
                    // Retry a failed transport read. Idle subscriptions wait on changes.
                    tokio::select! {
                        change = connection.changed() => { change?; }
                        change = changes.next() => { change.context("Conn inventory notifications ended")?; }
                        () = tokio::time::sleep(RETRY) => {}
                    }
                    continue;
                }
            }
            tokio::select! {
                change = connection.changed() => change?,
                change = changes.next() => { change.context("Conn inventory notifications ended")?; }
                result = workers.join_next(), if !workers.is_empty() => {
                    if let Some(Err(error)) = result
                        && !error.is_cancelled()
                    {
                        tracing::warn!("Conn subscription worker ended");
                    }
                }
            }
        }
    }

    async fn relay_instance<O: Outbox>(&self, id: u64, publisher: &O) {
        let mut state = State::default();
        let mut session = None;
        let mut delay = RETRY;
        loop {
            if let Some(current) = &session {
                let mut sink = Sink {
                    id,
                    instances: &self.instances,
                    publisher,
                    state: &mut state,
                };
                let (synchronized, error) = self.stream(current, &mut sink).await;
                if synchronized {
                    delay = RETRY;
                }
                if matches!(error, http::EventError::Auth) {
                    session = None;
                }
                tracing::debug!(instance = id, %error, "reconnecting Conn events");
            } else {
                match self.instances.session(id, Access::Observe).await {
                    Ok(issued) => {
                        session = Some(issued);
                        continue;
                    }
                    Err(_) => tracing::debug!(instance = id, "Conn event session unavailable"),
                }
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    }

    /// Follows one Instance's events until the stream ends. After a thread's run ends, it asks
    /// Conn Server, with one held `conn_thread_wait` per thread, to answer once the agent's work
    /// is settled, and relays that as [`Event::WorkSettled`]. The waits end with the stream.
    async fn stream<O: Outbox>(
        &self,
        session: &Session,
        sink: &mut Sink<'_, I, O>,
    ) -> (bool, http::EventError) {
        let mut lines = match session.events(&self.http).await {
            Ok(lines) => lines,
            Err(error) => return (false, error),
        };
        let mut waits = Waits::default();
        let mut data = None;
        let mut snapshot = Some(Vec::new());
        let end = loop {
            waits.open(&self.http, session, sink.state);
            tokio::select! {
                line = lines.next() => {
                    let Some(Ok(line)) = line else {
                        break http::EventError::Disconnected;
                    };
                    if let Some(content) = line.strip_prefix("data:") {
                        // Conn emits one JSON data line per frame.
                        data = Some(content.trim_start().to_owned());
                    }
                    if !line.is_empty() {
                        continue;
                    }
                    let Some(frame) = data.take() else { continue };
                    let Ok(event) = serde_json::from_str::<WireEvent>(&frame) else {
                        continue;
                    };
                    if event.version != 1 {
                        continue;
                    }
                    match event.notification {
                        Notification::Synchronized { .. } => {
                            if let Some(initial) = snapshot.take() {
                                sink.reconcile(initial, event.occurred_at).await;
                            }
                        }
                        Notification::Thread(thread) => {
                            let Some(observation) =
                                thread.observation(sink.id, event.event_id, event.occurred_at)
                            else {
                                continue;
                            };
                            if let Some(snapshot) = &mut snapshot {
                                if snapshot.len() == MAX_SNAPSHOT_EVENTS {
                                    break http::EventError::Disconnected;
                                }
                                snapshot.push(observation);
                            } else {
                                sink.emit(observation).await;
                            }
                        }
                    }
                }
                Some(done) = waits.tasks.join_next(), if !waits.tasks.is_empty() => {
                    let Ok((thread, outcome)) = done else { continue };
                    let Some(open) = waits.open.remove(&thread) else { continue };
                    match outcome {
                        Ok(run) => sink.settled(&open, run).await,
                        Err(WaitEnd::Refused(message)) => sink.refused(&open, message).await,
                        // An expired session: renew it with the stream, unless a renewed one
                        // was refused before any wait was accepted on it.
                        Err(WaitEnd::Auth)
                            if waits.accepted.swap(false, Ordering::SeqCst) || !sink.state.auth_retry =>
                        {
                            sink.state.auth_retry = true;
                            break http::EventError::Auth;
                        }
                        Err(WaitEnd::Auth) => {
                            let message = "Conn Server refused to report when the agent's work settles: it refused the node's read-only session for conn_thread_wait (HTTP 401 or 403), also after a new session.";
                            sink.refused(&open, message.into()).await;
                        }
                        // Re-establish the waits with the stream.
                        Err(WaitEnd::Dropped) => break http::EventError::Disconnected,
                    }
                }
            }
        };
        (snapshot.is_none(), end)
    }
}

/// The settle waits of one stream connection: at most one per thread.
#[derive(Default)]
struct Waits {
    tasks: JoinSet<(String, Result<String, WaitEnd>)>,
    /// The thread's wait: the end event that opened it, and the newest end event seen since.
    open: HashMap<String, Open>,
    /// A wait call was accepted since the session was last renewed.
    accepted: Arc<AtomicBool>,
}

struct Open {
    end: Observation,
    latest: String,
}

impl Waits {
    /// Opens a wait for each thread whose run ended, unless one is open, or its work already
    /// settled after that same end event (a replay after a reconnect).
    fn open(&mut self, http: &reqwest::Client, session: &Session, state: &mut State) {
        for end in std::mem::take(&mut state.wanted) {
            if let Some(open) = self.open.get_mut(&end.thread_id) {
                open.latest = end.event_id;
                continue;
            }
            if state.answered.get(&end.thread_id) == Some(&end.event_id) {
                continue;
            }
            if self.open.len() >= MAX_WAITS {
                tracing::warn!(
                    instance = end.instance_id,
                    "too many Conn settle waits; the thread waits for its next end event"
                );
                continue;
            }
            let (http, session, thread, accepted) = (
                http.clone(),
                session.clone(),
                end.thread_id.clone(),
                self.accepted.clone(),
            );
            self.tasks.spawn(async move {
                let outcome = wait_settled(&http, &session, &thread, &accepted).await;
                (thread, outcome)
            });
            self.open.insert(
                end.thread_id.clone(),
                Open {
                    latest: end.event_id.clone(),
                    end,
                },
            );
        }
    }
}

/// Holds `conn_thread_wait` open on `thread` until Conn answers that its work is settled,
/// asking again each time a wait reaches Conn's limit. The result run, or how it ended.
async fn wait_settled(
    http: &reqwest::Client,
    session: &Session,
    thread: &str,
    accepted: &AtomicBool,
) -> Result<String, WaitEnd> {
    let mcp = session.wait_session(http).await?;
    let outcome = loop {
        match mcp.wait_settled(http, thread).await {
            Ok(Some(run)) => {
                accepted.store(true, Ordering::SeqCst);
                break Ok(run);
            }
            Ok(None) => accepted.store(true, Ordering::SeqCst),
            Err(end) => break Err(end),
        }
    };
    mcp.close(http);
    outcome
}

/// Where a relay stores its observations: the Gateway's JetStream subject.
trait Outbox: Sync {
    fn publish(&self, observation: &Observation) -> impl Future<Output = ()> + Send;
}

impl Outbox for Publisher {
    async fn publish(&self, observation: &Observation) {
        self.store(observation).await;
    }
}

#[derive(Clone)]
struct Publisher {
    js: jetstream::Context,
    subject: String,
    connection: watch::Receiver<(u64, bool)>,
}

impl Publisher {
    async fn store(&self, observation: &Observation) {
        let payload = serde_json::to_vec(observation).expect("Conn observations serialize to JSON");
        let message_id = format!(
            "{}:{}:{}",
            self.subject, observation.instance_id, observation.event_id
        );
        let mut connection = self.connection.clone();
        loop {
            if connection.wait_for(|(_, online)| *online).await.is_err() {
                return;
            }
            let stored = async {
                self.js
                    .send_publish(
                        self.subject.clone(),
                        jetstream::message::PublishMessage::build()
                            .payload(payload.clone().into())
                            .message_id(&message_id),
                    )
                    .await?
                    .await?;
                Ok::<_, jetstream::context::PublishError>(())
            };
            match stored.await {
                Ok(()) => return,
                Err(error) => {
                    tracing::debug!(%error, "retrying Conn observation delivery");
                    tokio::select! {
                        _ = connection.changed() => {}
                        () = tokio::time::sleep(RETRY) => {}
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct State {
    pending: HashMap<String, Observation>,
    ids: HashSet<String>,
    order: VecDeque<String>,
    /// `(thread, run)` for each `turn_finished` relayed since that thread's last settle.
    ended: VecDeque<(String, String)>,
    /// End events of followed, non-delegated threads that want a settle wait.
    wanted: Vec<Observation>,
    /// Per thread, the newest end event its work settled after, or was refused after.
    answered: HashMap<String, String>,
    /// The session was renewed because Conn refused it for a wait.
    auth_retry: bool,
}

impl State {
    /// The runs that ended on `thread` since its last settle, oldest first, with `run`
    /// last; at most [`SETTLED_RECEIPTS`]. They are forgotten here.
    fn settle(&mut self, thread: &str, run: &str) -> Vec<String> {
        let mut runs = Vec::new();
        self.ended.retain(|(ended_thread, ended_run)| {
            if ended_thread != thread {
                return true;
            }
            if ended_run != run {
                runs.push(ended_run.clone());
            }
            false
        });
        runs.push(run.to_owned());
        let excess = runs.len().saturating_sub(SETTLED_RECEIPTS);
        runs.drain(..excess);
        runs
    }
}

struct Sink<'a, I, O> {
    id: u64,
    instances: &'a I,
    publisher: &'a O,
    state: &'a mut State,
}

impl<I: Instances, O: Outbox> Sink<'_, I, O> {
    fn answer(&mut self, open: &Open) {
        if self.state.answered.len() >= ANSWERED {
            self.state.answered.clear();
        }
        self.state
            .answered
            .insert(open.end.thread_id.clone(), open.latest.clone());
    }

    /// The thread's work is settled with `run` as Conn's result: relay it once. Its event ID
    /// names the result run, so a replayed or repeated wait relays nothing new.
    async fn settled(&mut self, open: &Open, run: String) {
        self.answer(open);
        self.emit(Observation {
            event_id: format!("{}:work_settled:{run}", open.end.thread_id),
            occurred_at: Utc::now(),
            initial: false,
            event: Event::WorkSettled {
                run_id: run,
                receipts: Vec::new(),
            },
            ..open.end.clone()
        })
        .await;
    }

    /// Conn refused the wait for good: the task must show it.
    async fn refused(&mut self, open: &Open, message: String) {
        self.answer(open);
        self.emit(Observation {
            event_id: format!("{}:wait_refused:{}", open.end.thread_id, open.latest),
            occurred_at: Utc::now(),
            initial: false,
            event: Event::WaitRefused { message },
            ..open.end.clone()
        })
        .await;
    }

    async fn reconcile(&mut self, snapshot: Vec<Observation>, at: DateTime<Utc>) {
        let still_waiting: HashSet<_> = snapshot
            .iter()
            .filter_map(|o| pending(&o.event).map(|id| (o.thread_id.as_str(), id)))
            .collect();
        // Conn only reports current waits in the snapshot. Resolve stale requests before
        // forwarding new waits or terminal events, just as the live stream does.
        let cleared: Vec<_> = self
            .state
            .pending
            .values()
            .filter_map(|old| {
                let id = pending(&old.event)?;
                (!still_waiting.contains(&(old.thread_id.as_str(), id))).then(|| Observation {
                    event_id: format!("{}:input_resolved:{id}", old.thread_id),
                    occurred_at: at,
                    initial: true,
                    event: Event::Cleared {
                        request_id: id.to_owned(),
                    },
                    ..old.clone()
                })
            })
            .collect();
        for observation in cleared.into_iter().chain(snapshot) {
            self.emit(observation).await;
        }
    }

    async fn emit(&mut self, mut observation: Observation) {
        // A replayed end event opens a wait again if its thread has none and its work did not
        // settle after it; the event itself is relayed once.
        if matches!(
            observation.event,
            Event::TurnFinished { .. } | Event::TurnFailed { .. }
        ) && !observation.delegated
        {
            self.state.wanted.push(observation.clone());
        }
        if self.state.ids.contains(&observation.event_id) {
            return;
        }
        match &mut observation.event {
            Event::TurnFinished { run_id } => {
                if self.state.ended.len() == ENDED_RUNS {
                    self.state.ended.pop_front();
                }
                self.state
                    .ended
                    .push_back((observation.thread_id.clone(), run_id.clone()));
            }
            // The receipt is read once Conn says the agent's work is settled: a run can end
            // while a background command or subagent still works, and a later run writes it.
            Event::WorkSettled { run_id, receipts } => {
                for run in self.state.settle(&observation.thread_id, run_id) {
                    let receipt = if file_id(&run) {
                        self.instances.receipt(self.id, &run).await
                    } else {
                        ReceiptFile::Invalid
                    };
                    receipts.push(RunReceipt {
                        run_id: run,
                        receipt,
                    });
                }
            }
            _ => {}
        }
        self.publisher.publish(&observation).await;
        let id = observation.event_id.clone();
        if pending(&observation.event).is_some() {
            self.state
                .pending
                .insert(observation.thread_id.clone(), observation);
        } else if let Event::Cleared { request_id } = observation.event
            && self
                .state
                .pending
                .get(&observation.thread_id)
                .and_then(|current| pending(&current.event))
                == Some(&request_id)
        {
            self.state.pending.remove(&observation.thread_id);
        }
        self.state.ids.insert(id.clone());
        self.state.order.push_back(id);
        if self.state.order.len() > SEEN_EVENTS
            && let Some(expired) = self.state.order.pop_front()
        {
            self.state.ids.remove(&expired);
        }
    }
}

fn pending(event: &Event) -> Option<&str> {
    match event {
        Event::Input { request_id, .. } | Event::Approval { request_id, .. } => Some(request_id),
        _ => None,
    }
}

/// A Conn run ID is one filename component. Conn's own IDs contain colons.
pub fn file_id(id: &str) -> bool {
    (1..=192).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireEvent {
    version: u32,
    event_id: String,
    occurred_at: DateTime<Utc>,
    #[serde(flatten)]
    notification: Notification,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Notification {
    Synchronized {
        #[serde(rename = "type")]
        _kind: Synchronized,
    },
    Thread(WireThread),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Synchronized {
    Synchronized,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThread {
    thread_id: String,
    project_id: String,
    delegated: bool,
    initial: bool,
    #[serde(flatten)]
    event: WireKind,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum WireKind {
    TurnFinished {
        run_id: String,
    },
    TurnFailed {
        run_id: String,
        error_class: Option<String>,
        error_code: Option<String>,
    },
    WaitingForInput {
        kind: WaitKind,
        run_id: Option<String>,
        request_id: String,
    },
    InputResolved {
        request_id: String,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum WaitKind {
    Input,
    Approval,
}

impl WireThread {
    fn observation(
        self,
        instance_id: u64,
        event_id: String,
        occurred_at: DateTime<Utc>,
    ) -> Option<Observation> {
        if event_id.is_empty()
            || event_id.len() > 1024
            || !event_id.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        if !wire_id(&self.thread_id) {
            return None;
        }
        let event = match self.event {
            WireKind::TurnFinished { run_id } => Event::TurnFinished { run_id },
            WireKind::TurnFailed {
                run_id,
                error_class,
                error_code,
            } => Event::TurnFailed {
                run_id,
                error_class,
                error_code,
            },
            WireKind::WaitingForInput {
                kind: WaitKind::Input,
                run_id,
                request_id,
            } => Event::Input { run_id, request_id },
            WireKind::WaitingForInput {
                kind: WaitKind::Approval,
                run_id,
                request_id,
            } => Event::Approval { run_id, request_id },
            WireKind::InputResolved { request_id } => Event::Cleared { request_id },
        };
        let request_id = match &event {
            Event::Input { request_id, .. }
            | Event::Approval { request_id, .. }
            | Event::Cleared { request_id } => Some(request_id.as_str()),
            _ => None,
        };
        if request_id.is_some_and(|id| !wire_id(id)) {
            return None;
        }
        Some(Observation {
            instance_id,
            event_id,
            thread_id: self.thread_id,
            project_id: self.project_id,
            delegated: self.delegated,
            initial: self.initial,
            occurred_at,
            event,
        })
    }
}

fn wire_id(id: &str) -> bool {
    (1..=384).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic())
}

#[cfg(test)]
mod tests {
    use super::*;

    mod fake_conn {
        //! A Conn Server stand-in: an event stream the test writes, and `/mcp` whose
        //! `conn_thread_wait` calls the test answers one by one.

        use std::sync::Mutex;

        use axum::{
            Json, Router,
            body::Body,
            extract::State as Shared,
            http::{HeaderMap, StatusCode},
            response::{IntoResponse as _, Response},
            routing::get,
        };
        use serde_json::{Value, json};
        use tokio::sync::{mpsc, oneshot};

        use super::*;

        /// One held `conn_thread_wait`: its arguments and the answer the test gives.
        pub struct Wait {
            pub arguments: Value,
            pub reply: oneshot::Sender<(StatusCode, Value)>,
        }

        #[derive(Clone)]
        struct Fake {
            streams: mpsc::UnboundedSender<mpsc::UnboundedSender<String>>,
            waits: mpsc::UnboundedSender<Wait>,
        }

        pub struct Conn {
            pub origin: String,
            pub streams: mpsc::UnboundedReceiver<mpsc::UnboundedSender<String>>,
            pub waits: mpsc::UnboundedReceiver<Wait>,
        }

        pub async fn start() -> Conn {
            let (streams, stream_rx) = mpsc::unbounded_channel();
            let (waits, wait_rx) = mpsc::unbounded_channel();
            let router = Router::new()
                .route("/api/orbit/events", get(events))
                .route(
                    "/mcp",
                    axum::routing::post(mcp).delete(|| async { StatusCode::NO_CONTENT }),
                )
                .with_state(Fake { streams, waits });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Conn {
                origin,
                streams: stream_rx,
                waits: wait_rx,
            }
        }

        async fn events(Shared(fake): Shared<Fake>) -> Response {
            let (frames, rx) = mpsc::unbounded_channel::<String>();
            fake.streams.send(frames).unwrap();
            let body = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|frame| (Ok::<_, std::io::Error>(frame), rx))
            });
            Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(body))
                .unwrap()
        }

        async fn mcp(
            Shared(fake): Shared<Fake>,
            headers: HeaderMap,
            Json(request): Json<Value>,
        ) -> Response {
            assert!(
                headers["authorization"]
                    .to_str()
                    .unwrap()
                    .starts_with("Bearer observe-")
            );
            match request["method"].as_str() {
                Some("initialize") => Response::builder()
                    .header("mcp-session-id", "wait-mcp")
                    .body(Body::empty())
                    .unwrap(),
                Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
                _ => {
                    assert_eq!(headers["mcp-session-id"], "wait-mcp");
                    assert_eq!(request["params"]["name"], "conn_thread_wait");
                    let (reply, answer) = oneshot::channel();
                    fake.waits
                        .send(Wait {
                            arguments: request["params"]["arguments"].clone(),
                            reply,
                        })
                        .unwrap();
                    let Ok((status, body)) = answer.await else {
                        return StatusCode::BAD_GATEWAY.into_response();
                    };
                    if status != StatusCode::OK {
                        return status.into_response();
                    }
                    // As Conn answers: an SSE frame, after a notification.
                    let note =
                        json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
                    let reply = json!({"jsonrpc": "2.0", "id": 1, "result": body});
                    Response::builder()
                        .header("content-type", "text/event-stream")
                        .body(Body::from(format!(
                            "event: message\ndata: {note}\n\nevent: message\ndata: {reply}\n\n"
                        )))
                        .unwrap()
                }
            }
        }

        /// The guest: sessions numbered by issue, receipts recorded as they are read.
        #[derive(Default)]
        pub struct Guest {
            pub origin: String,
            pub sessions: Mutex<u32>,
            pub receipts: Arc<Mutex<Vec<String>>>,
        }

        impl Instances for Guest {
            async fn session(&self, _: u64, access: Access) -> Result<Session, String> {
                assert!(matches!(access, Access::Observe));
                let mut n = self.sessions.lock().unwrap();
                *n += 1;
                Ok(Session::new(
                    self.origin.clone(),
                    zeroize::Zeroizing::new(format!("observe-{n}")),
                ))
            }

            async fn receipt(&self, _: u64, run: &str) -> ReceiptFile {
                self.receipts.lock().unwrap().push(run.to_owned());
                ReceiptFile::Present(format!("receipt of {run}"))
            }
        }

        /// Collects the relay's observations.
        pub struct Collect(pub mpsc::UnboundedSender<Observation>);

        impl Outbox for Collect {
            async fn publish(&self, observation: &Observation) {
                let _ = self.0.send(observation.clone());
            }
        }

        pub fn frame(
            stream: &mpsc::UnboundedSender<String>,
            id: &str,
            kind: &str,
            thread: &str,
            extra: Value,
        ) {
            let mut event = json!({"version": 1, "eventId": id, "type": kind,
                "occurredAt": "2026-12-16T10:00:00Z"});
            if kind != "synchronized" {
                event["threadId"] = json!(thread);
                event["projectId"] = json!("p");
                event["initial"] = json!(false);
                event["delegated"] = json!(thread.starts_with("delegated"));
            }
            event
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            stream
                .send(format!("id: {id}\nevent: {kind}\ndata: {event}\n\n"))
                .unwrap();
        }

        pub fn settled(run: &str) -> (StatusCode, Value) {
            (
                StatusCode::OK,
                json!({"isError": false, "structuredContent": {
                "threadId": "t", "timedOut": false, "status": "completed", "newField": 1,
                "resultRun": {"runId": run, "status": "completed"}}}),
            )
        }

        pub fn timed_out() -> (StatusCode, Value) {
            (
                StatusCode::OK,
                json!({"isError": false, "structuredContent": {
                "threadId": "t", "timedOut": true, "status": "completed"}}),
            )
        }
    }

    use fake_conn::{Collect, Guest, frame};
    use serde_json::json;

    const STEP: Duration = Duration::from_secs(10);

    async fn next<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(STEP, rx.recv())
            .await
            .expect("in time")
            .expect("open")
    }

    /// A running relay, its observations, its receipt reads and the relay itself.
    type Running = (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<Observation>,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<Relay<Guest>>,
    );

    /// A relay for Instance 7 of a fake Conn Server, its observations and its receipt reads.
    fn relay(conn: &fake_conn::Conn) -> Running {
        let guest = Guest {
            origin: conn.origin.clone(),
            ..Guest::default()
        };
        let receipts = guest.receipts.clone();
        let relay = Arc::new(Relay::new(guest, "/srv/workspace").unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let running = relay.clone();
        let task = tokio::spawn(async move { running.relay_instance(7, &Collect(tx)).await });
        (task, rx, receipts, relay)
    }

    /// After `turn_finished`, one held wait; nothing settles or reads a receipt while it is
    /// held, a second `turn_finished` opens no second wait, a timed-out wait is asked again,
    /// and the settled answer relays exactly one settle with the receipts read then. A
    /// reconnect that replays the end event relays no second settle.
    #[tokio::test]
    async fn a_held_wait_relays_one_settle_after_the_work_settles() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, receipts, relay) = relay(&conn);
        let stream = next(&mut conn.streams).await;
        frame(&stream, "sync", "synchronized", "", json!({}));
        frame(
            &stream,
            "t1:turn_finished:r1",
            "turn_finished",
            "t1",
            json!({"runId": "r1"}),
        );
        assert!(
            matches!(next(&mut seen).await.event, Event::TurnFinished { ref run_id } if run_id == "r1")
        );
        let wait = next(&mut conn.waits).await;
        assert_eq!(
            wait.arguments,
            json!({"threadId": "t1", "untilDelegatedWorkSettled": true, "timeoutMs": 3_600_000})
        );

        // The wake's run ends while the wait is held: relayed, no second wait. A delegated
        // child's end opens none; another thread's end opens its own.
        frame(
            &stream,
            "t1:turn_finished:r2",
            "turn_finished",
            "t1",
            json!({"runId": "r2"}),
        );
        frame(
            &stream,
            "delegated-1:turn_finished:c1",
            "turn_finished",
            "delegated-1",
            json!({"runId": "c1"}),
        );
        frame(
            &stream,
            "t2:turn_finished:x1",
            "turn_finished",
            "t2",
            json!({"runId": "x1"}),
        );
        for run in ["r2", "c1", "x1"] {
            assert!(
                matches!(next(&mut seen).await.event, Event::TurnFinished { ref run_id } if run_id == run)
            );
        }
        let other = next(&mut conn.waits).await;
        assert_eq!(other.arguments["threadId"], "t2");
        assert!(
            receipts.lock().unwrap().is_empty(),
            "no receipt while the work goes on"
        );

        // Conn's limit: asked again, nothing relayed.
        wait.reply.send(fake_conn::timed_out()).unwrap();
        let again = next(&mut conn.waits).await;
        assert_eq!(again.arguments["threadId"], "t1");
        assert!(seen.try_recv().is_err());

        again.reply.send(fake_conn::settled("r2")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(settle.event_id, "t1:work_settled:r2");
        assert_eq!(settle.thread_id, "t1");
        assert_eq!(
            settle.event,
            Event::WorkSettled {
                run_id: "r2".into(),
                receipts: ["r1", "r2"]
                    .map(|run| RunReceipt {
                        run_id: run.into(),
                        receipt: ReceiptFile::Present(format!("receipt of {run}")),
                    })
                    .into(),
            }
        );
        assert_eq!(*receipts.lock().unwrap(), ["r1", "r2"]);

        // The stream drops; the replay of t1's end opens no wait and relays nothing again.
        drop(stream);
        drop(other);
        let stream = next(&mut conn.streams).await;
        frame(
            &stream,
            "t1:turn_finished:r2",
            "turn_finished",
            "t1",
            json!({"runId": "r2"}),
        );
        frame(&stream, "sync", "synchronized", "", json!({}));
        frame(
            &stream,
            "t3:turn_finished:z1",
            "turn_finished",
            "t3",
            json!({"runId": "z1"}),
        );
        // Only t3's end opens a wait: t1's work already settled after the replayed end.
        let fresh = next(&mut conn.waits).await;
        assert_eq!(fresh.arguments["threadId"], "t3");
        assert!(
            matches!(next(&mut seen).await.event, Event::TurnFinished { ref run_id } if run_id == "z1")
        );
        assert!(seen.try_recv().is_err(), "no second settle for r2");
        assert!(conn.waits.try_recv().is_err(), "no wait for t1");
        drop(fresh);
        task.abort();
        drop(relay);
    }

    /// Conn refuses the wait for good: the thread gets a refusal to show. A session Conn
    /// refuses is renewed once; a renewed one refused too is a refusal. A dropped wait is
    /// opened again with the stream.
    #[tokio::test]
    async fn a_refused_wait_is_relayed_and_a_dropped_one_is_asked_again() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, relay) = relay(&conn);
        let stream = next(&mut conn.streams).await;
        frame(&stream, "sync", "synchronized", "", json!({}));
        frame(
            &stream,
            "t1:turn_finished:r1",
            "turn_finished",
            "t1",
            json!({"runId": "r1"}),
        );
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send((
                axum::http::StatusCode::OK,
                json!({"isError": true, "content": [{"type": "text", "text": "Unknown tool:\nconn_thread_wait"}]}),
            ))
            .unwrap();
        let refused = next(&mut seen).await;
        assert_eq!(refused.thread_id, "t1");
        assert_eq!(refused.event_id, "t1:wait_refused:t1:turn_finished:r1");
        assert_eq!(
            refused.event,
            Event::WaitRefused {
                message: "Conn Server refused to report when the agent's work settles: Unknown tool: conn_thread_wait".into()
            }
        );

        // A dropped wait: the stream reconnects and the replay opens the wait again.
        frame(
            &stream,
            "t2:turn_finished:x1",
            "turn_finished",
            "t2",
            json!({"runId": "x1"}),
        );
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send((axum::http::StatusCode::BAD_GATEWAY, json!({})))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(
            *relay.instances.sessions.lock().unwrap(),
            1,
            "the same session"
        );
        frame(
            &stream,
            "t2:turn_finished:x1",
            "turn_finished",
            "t2",
            json!({"runId": "x1"}),
        );
        frame(&stream, "sync", "synchronized", "", json!({}));
        let again = next(&mut conn.waits).await;
        assert_eq!(again.arguments["threadId"], "t2");

        // Refused sessions: renewed once, then a refusal.
        again
            .reply
            .send((axum::http::StatusCode::UNAUTHORIZED, json!({})))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(
            *relay.instances.sessions.lock().unwrap(),
            2,
            "a new session"
        );
        frame(
            &stream,
            "t2:turn_finished:x1",
            "turn_finished",
            "t2",
            json!({"runId": "x1"}),
        );
        frame(&stream, "sync", "synchronized", "", json!({}));
        next(&mut conn.waits)
            .await
            .reply
            .send((axum::http::StatusCode::FORBIDDEN, json!({})))
            .unwrap();
        let refused = next(&mut seen).await;
        assert!(
            matches!(&refused.event, Event::WaitRefused { message } if message.contains("HTTP 401 or 403")),
            "{refused:?}"
        );
        assert_eq!(refused.thread_id, "t2");
        task.abort();
    }

    #[test]
    fn the_connection_generation_advances_only_when_the_state_changes() {
        let (state, seen) = watch::channel((0, false));
        set_connected(&state, false);
        assert_eq!(*seen.borrow(), (0, false));
        set_connected(&state, true);
        set_connected(&state, true);
        assert_eq!(*seen.borrow(), (1, true));
        set_connected(&state, false);
        assert_eq!(*seen.borrow(), (2, false));
    }

    /// A settle takes the runs that ended on its thread since its last settle, its own run
    /// last, and leaves other threads' runs for their own settle.
    #[test]
    fn a_settle_takes_its_threads_ended_runs() {
        let mut state = State::default();
        for (thread, run) in [("t1", "r1"), ("t2", "x1"), ("t1", "r2"), ("t1", "r3")] {
            state.ended.push_back((thread.into(), run.into()));
        }
        assert_eq!(state.settle("t1", "r3"), ["r1", "r2", "r3"]);
        assert_eq!(state.settle("t1", "r4"), ["r4"], "taken once");
        assert_eq!(state.settle("t2", "x2"), ["x1", "x2"]);
        assert!(state.ended.is_empty());

        for run in 0..SETTLED_RECEIPTS + 4 {
            state.ended.push_back(("t1".into(), format!("r{run}")));
        }
        let newest = state.settle("t1", "last");
        assert_eq!(newest.len(), SETTLED_RECEIPTS);
        assert_eq!(newest.last().map(String::as_str), Some("last"));
        assert_eq!(newest[0], "r5");
    }

    #[test]
    fn run_ids_are_single_receipt_filename_components() {
        assert!(file_id("run:mcp:launch:task:3"));
        for malformed in [
            "",
            "..",
            "../receipt",
            "run:/etc/hosts",
            "run:with
newline",
        ] {
            assert!(!file_id(malformed));
        }
    }
}
