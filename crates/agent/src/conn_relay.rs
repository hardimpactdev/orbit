//! Follows Conn's sidecar stream and forwards its observations to the Gateway.

mod handoffs;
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

pub use handoffs::Handoffs;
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
/// Receipt files read when one thread's work settles, at most: its newest runs first.
const SETTLED_RECEIPTS: usize = 16;
/// Receipt bytes one settle carries, at most, as JSON-encoded on the wire (escapes included), so the observation fits
/// one NATS message (1 MiB by default) with room for its envelope.
const SETTLED_BYTES: usize = 768 * 1024;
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
    /// The run IDs that have a receipt file in the task checkout's receipts folder.
    fn receipt_names(
        &self,
        instance: u64,
    ) -> impl Future<Output = Result<Vec<String>, String>> + Send;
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
    /// Settle waits one Instance's stream holds open at once.
    wait_slots: usize,
    /// The receipt handoff IDs of the prompts this relay sent, read first when their thread settles.
    handoffs: Handoffs,
}

impl<I: Instances> Relay<I> {
    pub fn new(instances: I, workspace: &'static str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            instances,
            workspace,
            wait_slots: MAX_WAITS,
            handoffs: Handoffs::memory(),
            http: orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(45))
                .build()?,
        })
    }

    /// Keeps the handoff IDs in `path`, in the agent's own state folder, so a restart still reads them first.
    #[must_use]
    pub fn with_handoffs(mut self, path: std::path::PathBuf) -> Self {
        self.handoffs = Handoffs::open(path);
        self
    }

    /// Sends the prompt and returns when Conn accepts it. The prompt's handoff ID, its request ID, is recorded for its
    /// thread once the thread is known (an existing one, or the one just launched) and before the prompt is sent, so a
    /// relay that stops, or loses Conn's answer, right after Conn accepts the prompt still reads that receipt first.
    pub async fn task_turn(&self, call: TaskTurn) -> Result<TaskTurnReply, String> {
        let instance = call.instance_id;
        let handoff = call.request_id.to_string();
        let record = |thread: &str| self.handoffs.record(instance, thread, &handoff);
        // The Gateway call expires before the NATS reply permission does.
        tokio::time::timeout(Duration::from_secs(45), async {
            let session = self.instances.session(instance, Access::Prompt).await?;
            session
                .turn(&self.http, self.workspace, call, &record)
                .await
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
        let mut session: Option<Observe> = None;
        // The next session replaces one Conn refused for a wait.
        let mut renewing = false;
        let mut delay = RETRY;
        loop {
            if let Some(current) = &session {
                let mut sink = Sink {
                    id,
                    instances: &self.instances,
                    handoffs: &self.handoffs,
                    publisher,
                    state: &mut state,
                };
                let (synchronized, error) = self.stream(current, &mut sink).await;
                if synchronized {
                    delay = RETRY;
                }
                if matches!(error, http::EventError::Auth) {
                    renewing = state.reauth.is_some();
                    session = None;
                }
                tracing::debug!(instance = id, %error, "reconnecting Conn events");
            } else {
                match self.instances.session(id, Access::Observe).await {
                    Ok(issued) => {
                        session = Some(Observe {
                            session: issued,
                            accepted: Arc::default(),
                            renewed: std::mem::take(&mut renewing),
                        });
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
        observe: &Observe,
        sink: &mut Sink<'_, I, O>,
    ) -> (bool, http::EventError) {
        let mut lines = match observe.session.events(&self.http).await {
            Ok(lines) => lines,
            Err(error) => return (false, error),
        };
        // The wait Conn refused the previous session for is asked again at once, on this one.
        if let Some(end) = sink.state.reauth.take() {
            sink.state.wanted.push(end);
        }
        let mut waits = Waits::default();
        let mut data = None;
        let mut snapshot = Some(Vec::new());
        let end = loop {
            // A settle held for its run's end event goes out now that the end has.
            for (open, run) in std::mem::take(&mut sink.state.released) {
                sink.publish_settle(&open, run).await;
            }
            waits.open(&self.http, observe, sink.state, self.wait_slots);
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
                        // An interrupted run is not relayed, but it ended: a settle held for it
                        // goes out.
                        Notification::Thread(WireThread {
                            thread_id,
                            event: WireKind::TurnInterrupted { run_id },
                            ..
                        }) => sink.state.end_seen(&thread_id, &run_id),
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
                        Ok(run) => sink.settled(open, run).await,
                        Err(WaitEnd::Refused(message)) => sink.refused(&open, message).await,
                        // Conn refused a session it had just issued, before accepting any
                        // wait on it: a refusal for good.
                        Err(WaitEnd::Auth)
                            if observe.renewed && !observe.accepted.load(Ordering::SeqCst) =>
                        {
                            let message = "Conn Server refused to report when the agent's work settles: it refused the node's read-only session for conn_thread_wait (HTTP 401 or 403), also a session issued for it just now.";
                            sink.refused(&open, message.into()).await;
                        }
                        // An expired session: renew it, as often as it expires, and ask again.
                        Err(WaitEnd::Auth) => {
                            sink.state.reauth = Some(open.end);
                            break http::EventError::Auth;
                        }
                        // Re-establish the waits with the stream.
                        Err(WaitEnd::Dropped | WaitEnd::Evicted) => {
                            break http::EventError::Disconnected;
                        }
                    }
                }
            }
        };
        (snapshot.is_none(), end)
    }
}

/// The read-only session a stream and its settle waits use.
struct Observe {
    session: Session,
    /// Conn accepted a wait on this session.
    accepted: Arc<AtomicBool>,
    /// Issued because Conn refused the previous session for a wait.
    renewed: bool,
}

/// The settle waits of one stream connection: at most one per thread.
#[derive(Default)]
struct Waits {
    tasks: JoinSet<(String, Result<String, WaitEnd>)>,
    /// The thread's wait: the end event that opened it, and the newest end event seen since.
    open: HashMap<String, Open>,
}

#[derive(Clone)]
struct Open {
    end: Observation,
    /// The newest end event of the thread since the wait opened, and its run.
    latest: String,
    latest_run: String,
}

/// The run an end event names.
fn ended_run(end: &Observation) -> &str {
    match &end.event {
        Event::TurnFinished { run_id } | Event::TurnFailed { run_id, .. } => run_id,
        _ => "",
    }
}

impl Waits {
    /// Opens a wait for each thread whose run ended, unless one is open, or its work already
    /// settled after that same end event (a replay after a reconnect). Past `slots` open
    /// waits, an end waits in `state.wanted` until a wait ends: never dropped.
    fn open(&mut self, http: &reqwest::Client, observe: &Observe, state: &mut State, slots: usize) {
        let mut queued: Vec<Observation> = Vec::new();
        for end in std::mem::take(&mut state.wanted) {
            if let Some(open) = self.open.get_mut(&end.thread_id) {
                open.latest_run = ended_run(&end).to_owned();
                open.latest = end.event_id;
                continue;
            }
            if state.answered.get(&end.thread_id) == Some(&end.event_id) {
                continue;
            }
            if self.open.len() >= slots {
                queued.retain(|other| other.thread_id != end.thread_id);
                queued.push(end);
                continue;
            }
            let (http, session, thread, accepted) = (
                http.clone(),
                observe.session.clone(),
                end.thread_id.clone(),
                observe.accepted.clone(),
            );
            self.tasks.spawn(async move {
                let outcome = wait_settled(&http, &session, &thread, &accepted).await;
                (thread, outcome)
            });
            self.open.insert(
                end.thread_id.clone(),
                Open {
                    latest: end.event_id.clone(),
                    latest_run: ended_run(&end).to_owned(),
                    end,
                },
            );
        }
        state.wanted = queued;
    }
}

/// Holds `conn_thread_wait` open on `thread` until Conn answers that its work is settled,
/// asking again each time a wait reaches Conn's limit, and on a new MCP session when Conn
/// evicted the old one. The result run, or how it ended. Dropping it closes its MCP session.
async fn wait_settled(
    http: &reqwest::Client,
    session: &Session,
    thread: &str,
    accepted: &AtomicBool,
) -> Result<String, WaitEnd> {
    let mut mcp = session.wait_session(http).await?;
    // No wait answered on this MCP session yet.
    let mut fresh = true;
    loop {
        match mcp.wait_settled(http, thread).await {
            Ok(Some(run)) => {
                accepted.store(true, Ordering::SeqCst);
                return Ok(run);
            }
            Ok(None) => {
                accepted.store(true, Ordering::SeqCst);
                fresh = false;
            }
            Err(WaitEnd::Evicted) if !fresh => {
                mcp = session.wait_session(http).await?;
                fresh = true;
            }
            Err(WaitEnd::Evicted) => {
                return Err(WaitEnd::Refused(
                    "Conn Server refused to report when the agent's work settles: it answered HTTP 404 on an MCP session it had just opened.".into(),
                ));
            }
            Err(end) => return Err(end),
        }
    }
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
    /// End events of followed, non-delegated threads that want a settle wait.
    wanted: Vec<Observation>,
    /// Per thread, the newest end event its work settled after, or was refused after.
    answered: HashMap<String, String>,
    /// The end whose wait Conn refused the session for: asked again on the next session.
    reauth: Option<Observation>,
    /// Per thread, the runs whose end event the relay has seen, newest last.
    ends: HashMap<String, Vec<String>>,
    /// Per thread, a settle Conn answered before the relay saw its result run end.
    held: HashMap<String, (Open, String)>,
    /// Held settles whose run's end the relay has now seen and relayed: to publish next.
    released: Vec<(Open, String)>,
}

impl State {
    /// Whether the relay has seen `run`'s end on `thread`, or the end of a later run of the
    /// thread (Conn's `run:<thread>:<n>`), so `run` has ended too.
    fn ended(&self, thread: &str, run: &str) -> bool {
        let prefix = format!("run:{thread}:");
        let ordinal = |run: &str| {
            run.strip_prefix(&prefix)
                .and_then(|n| n.parse::<u64>().ok())
        };
        self.ends.get(thread).is_some_and(|ends| {
            ends.iter()
                .any(|end| end == run || ordinal(end).zip(ordinal(run)).is_some_and(|(e, r)| e > r))
        })
    }

    /// `run` ended on `thread`: a settle held for it is released.
    fn end_seen(&mut self, thread: &str, run: &str) {
        if self.ends.len() >= ANSWERED && !self.ends.contains_key(thread) {
            self.ends.clear();
        }
        let ends = self.ends.entry(thread.to_owned()).or_default();
        if !ends.iter().any(|end| end == run) {
            if ends.len() == SETTLED_RECEIPTS {
                ends.remove(0);
            }
            ends.push(run.to_owned());
        }
        if self
            .held
            .get(thread)
            .is_some_and(|(_, held)| self.ended(thread, held))
            && let Some(held) = self.held.remove(thread)
        {
            self.released.push(held);
        }
    }
}

/// The receipt files to read for a settle of `thread`, at most [`SETTLED_RECEIPTS`]:
/// 1. the handoff IDs this relay prompted on the thread (`priority`), newest first;
/// 2. Conn's runs of this thread (`run:<thread>:<ordinal>`, named by turns a Gateway before handoff IDs sent), newest
///    first, the first half of the cap only;
/// 3. time-ordered (v7) UUIDs, the Tasks extension's handoff IDs, newest first;
/// 4. the thread's further runs, then other UUIDs, then the rest.
fn receipt_order(thread: &str, priority: &[String], mut runs: Vec<String>) -> Vec<String> {
    runs.sort();
    runs.dedup();
    let mut order: Vec<String> = priority
        .iter()
        .filter(|id| runs.binary_search(id).is_ok())
        .cloned()
        .collect();
    order.dedup();
    runs.retain(|run| !order.contains(run));
    let prefix = format!("run:{thread}:");
    let ordinal = |run: &str| {
        run.strip_prefix(&prefix)
            .and_then(|n| n.parse::<u64>().ok())
    };
    let mut own: Vec<(u64, String)> = Vec::new();
    let mut rest: Vec<(u8, String)> = Vec::new();
    for run in runs {
        match ordinal(&run) {
            Some(n) => own.push((n, run)),
            None => rest.push((handoff_rank(&run), run)),
        }
    }
    own.sort_by_key(|own| std::cmp::Reverse(own.0));
    let later = own.split_off(own.len().min(SETTLED_RECEIPTS / 2));
    rest.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
    order.extend(own.into_iter().map(|(_, run)| run));
    let (handoffs, others): (Vec<_>, Vec<_>) = rest.into_iter().partition(|(rank, _)| *rank == 0);
    order.extend(handoffs.into_iter().map(|(_, run)| run));
    order.extend(later.into_iter().map(|(_, run)| run));
    order.extend(others.into_iter().map(|(_, run)| run));
    order.truncate(SETTLED_RECEIPTS);
    order
}

/// How a receipt name that is not one of the thread's runs ranks: 0 for a time-ordered (v7) UUID, as the Tasks
/// extension generates for its handoff IDs; 1 for another UUID (a caller's); 2 for anything else.
fn handoff_rank(name: &str) -> u8 {
    match uuid::Uuid::try_parse(name) {
        Ok(id) if id.hyphenated().to_string() == name => {
            if id.get_version_num() == 7 {
                0
            } else {
                1
            }
        }
        _ => 2,
    }
}

/// Reads the receipts of a settle of `thread` in [`receipt_order`], within [`SETTLED_BYTES`] as encoded on the wire:
/// a receipt of text with many escaped characters can take six times its size there. The handoff IDs in `priority`
/// come first. Another receipt past the budget is left out; one of the priority handoff IDs that cannot fit even so is
/// relayed as [`ReceiptFile::Invalid`], so the Tasks extension says why instead of finding no receipt.
async fn read_receipts<I: Instances>(
    instances: &I,
    id: u64,
    thread: &str,
    priority: &[String],
    names: Vec<String>,
) -> Vec<RunReceipt> {
    let mut receipts = Vec::new();
    let mut bytes = 0;
    for name in receipt_order(thread, priority, names) {
        let receipt = instances.receipt(id, &name).await;
        let mut entry = RunReceipt {
            run_id: name,
            receipt,
        };
        let mut size = wire_size(&entry);
        if bytes + size > SETTLED_BYTES {
            if !priority.contains(&entry.run_id) {
                continue;
            }
            tracing::warn!(
                instance = id,
                receipt = %entry.run_id,
                size,
                "receipt too large to relay once encoded; relayed as invalid"
            );
            entry.receipt = ReceiptFile::Invalid;
            size = wire_size(&entry);
            if bytes + size > SETTLED_BYTES {
                continue;
            }
        }
        bytes += size;
        receipts.push(entry);
    }
    receipts
}

/// The bytes `receipt` takes in the settle's JSON, with the comma before it.
fn wire_size(receipt: &RunReceipt) -> usize {
    serde_json::to_vec(receipt).map_or(usize::MAX / 2, |json| json.len() + 1)
}

struct Sink<'a, I, O> {
    id: u64,
    instances: &'a I,
    handoffs: &'a Handoffs,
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

    /// The thread's work is settled with `run` as Conn's result: relay it once, after `run`'s
    /// end event, with the receipt files on disk then. Its event ID names the result run, so a
    /// replayed or repeated wait relays nothing new.
    async fn settled(&mut self, open: Open, run: String) {
        self.answer(&open);
        if self
            .state
            .ids
            .contains(&format!("{}:work_settled:{run}", open.end.thread_id))
        {
            return;
        }
        // Conn can answer before the relay reads `run`'s end from the stream: the end goes
        // out first, so the Tasks extension sees the turn end before its settle.
        if !self.state.ended(&open.end.thread_id, &run) {
            self.state
                .held
                .insert(open.end.thread_id.clone(), (open, run));
            return;
        }
        self.publish_settle(&open, run).await;
    }

    /// Relays the settle with the receipt files on disk now. A listing that fails is tried
    /// once more; failing again, it is reported on the task as a refusal, with its error.
    async fn publish_settle(&mut self, open: &Open, run: String) {
        let event_id = format!("{}:work_settled:{run}", open.end.thread_id);
        if self.state.ids.contains(&event_id) {
            return;
        }
        let names = match self.instances.receipt_names(self.id).await {
            Ok(names) => names,
            Err(_) => match self.instances.receipt_names(self.id).await {
                Ok(names) => names,
                Err(error) => {
                    let message = format!(
                        "Orbit could not read the agent's receipts in the task Instance: {error}"
                    );
                    self.refused(open, message).await;
                    return;
                }
            },
        };
        let thread = &open.end.thread_id;
        let priority = self.handoffs.of(self.id, thread);
        let receipts = read_receipts(self.instances, self.id, thread, &priority, names).await;
        self.emit(Observation {
            event_id,
            occurred_at: Utc::now(),
            initial: false,
            event: Event::WorkSettled {
                run_id: run,
                receipts,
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
            event: Event::WaitRefused {
                run_id: open.latest_run.clone(),
                message,
            },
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

    async fn emit(&mut self, observation: Observation) {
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
            if let Event::TurnFinished { run_id } | Event::TurnFailed { run_id, .. } =
                &observation.event
            {
                self.state.end_seen(&observation.thread_id, run_id);
            }
            return;
        }
        self.publisher.publish(&observation).await;
        // Only after the end event is relayed may a settle held for its run follow.
        if let Event::TurnFinished { run_id } | Event::TurnFailed { run_id, .. } =
            &observation.event
        {
            self.state.end_seen(&observation.thread_id, run_id);
        }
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
    /// Not relayed; the relay only notes that the run ended.
    TurnInterrupted {
        run_id: String,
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
            // Noted by the stream, never relayed.
            WireKind::TurnInterrupted { .. } => return None,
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
        use std::sync::atomic::AtomicUsize;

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

        /// MCP sessions Conn opened and closed.
        #[derive(Default)]
        pub struct Calls {
            pub opened: AtomicUsize,
            pub closed: AtomicUsize,
        }

        #[derive(Clone)]
        struct Fake {
            streams: mpsc::UnboundedSender<mpsc::UnboundedSender<String>>,
            waits: mpsc::UnboundedSender<Wait>,
            calls: Arc<Calls>,
        }

        pub struct Conn {
            pub origin: String,
            pub streams: mpsc::UnboundedReceiver<mpsc::UnboundedSender<String>>,
            pub waits: mpsc::UnboundedReceiver<Wait>,
            pub calls: Arc<Calls>,
        }

        pub async fn start() -> Conn {
            let (streams, stream_rx) = mpsc::unbounded_channel();
            let (waits, wait_rx) = mpsc::unbounded_channel();
            let calls = Arc::new(Calls::default());
            let router = Router::new()
                .route("/api/orbit/events", get(events))
                .route("/mcp", axum::routing::post(mcp).delete(close))
                .with_state(Fake {
                    streams,
                    waits,
                    calls: calls.clone(),
                });
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Conn {
                origin,
                streams: stream_rx,
                waits: wait_rx,
                calls,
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

        async fn close(Shared(fake): Shared<Fake>, headers: HeaderMap) -> StatusCode {
            assert_eq!(headers["mcp-session-id"], "wait-mcp");
            fake.calls.closed.fetch_add(1, Ordering::SeqCst);
            StatusCode::NO_CONTENT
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
                Some("initialize") => {
                    fake.calls.opened.fetch_add(1, Ordering::SeqCst);
                    Response::builder()
                        .header("mcp-session-id", "wait-mcp")
                        .body(Body::empty())
                        .unwrap()
                }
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

        /// The guest: sessions numbered by issue, the receipt files on its disk, and the
        /// receipts read.
        #[derive(Default)]
        pub struct Guest {
            pub origin: String,
            pub sessions: Mutex<u32>,
            pub disk: Arc<Mutex<Vec<String>>>,
            pub receipts: Arc<Mutex<Vec<String>>>,
            /// Listings to fail before one succeeds.
            pub list_failures: Mutex<usize>,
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
                if self.disk.lock().unwrap().iter().any(|file| file == run) {
                    ReceiptFile::Present(format!("receipt of {run}"))
                } else {
                    ReceiptFile::Missing
                }
            }

            async fn receipt_names(&self, _: u64) -> Result<Vec<String>, String> {
                {
                    let mut failures = self.list_failures.lock().unwrap();
                    if *failures > 0 {
                        *failures -= 1;
                        return Err("ls: cannot open directory: Permission denied".into());
                    }
                }
                Ok(self.disk.lock().unwrap().clone())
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

        /// `turn_finished` of `run` on `thread`.
        pub fn ended(stream: &mpsc::UnboundedSender<String>, thread: &str, run: &str) {
            frame(
                stream,
                &format!("{thread}:turn_finished:{run}"),
                "turn_finished",
                thread,
                json!({"runId": run}),
            );
        }

        pub fn synchronized(stream: &mpsc::UnboundedSender<String>) {
            frame(stream, "sync", "synchronized", "", json!({}));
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

        pub fn status(code: StatusCode) -> (StatusCode, Value) {
            (code, json!({}))
        }
    }

    use axum::http::StatusCode;
    use fake_conn::{Collect, Guest, ended, frame, settled, status, synchronized, timed_out};
    use serde_json::json;

    const STEP: Duration = Duration::from_secs(10);

    async fn next<T>(rx: &mut tokio::sync::mpsc::UnboundedReceiver<T>) -> T {
        tokio::time::timeout(STEP, rx.recv())
            .await
            .expect("in time")
            .expect("open")
    }

    /// Waits until `count` holds `value`.
    async fn reaches(count: &std::sync::atomic::AtomicUsize, value: usize) {
        tokio::time::timeout(STEP, async {
            while count.load(Ordering::SeqCst) < value {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("in time");
        assert_eq!(count.load(Ordering::SeqCst), value);
    }

    type Disk = Arc<std::sync::Mutex<Vec<String>>>;

    /// A running relay, its observations, its receipt reads and the relay itself.
    type Running = (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<Observation>,
        Disk,
        Arc<Relay<Guest>>,
    );

    fn disk(files: &[&str]) -> Disk {
        Arc::new(std::sync::Mutex::new(
            files.iter().map(|file| (*file).to_owned()).collect(),
        ))
    }

    /// A relay for Instance 7 of a fake Conn Server whose guest has the receipt files `disk`,
    /// with `slots` settle waits at most.
    fn relay(conn: &fake_conn::Conn, disk: Disk, slots: usize) -> Running {
        let guest = Guest {
            origin: conn.origin.clone(),
            disk,
            ..Guest::default()
        };
        let receipts = guest.receipts.clone();
        let mut relay = Relay::new(guest, "/srv/workspace").unwrap();
        relay.wait_slots = slots;
        let relay = Arc::new(relay);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let running = relay.clone();
        let task = tokio::spawn(async move { running.relay_instance(7, &Collect(tx)).await });
        (task, rx, receipts, relay)
    }

    fn finished_run(observation: &Observation) -> &str {
        match &observation.event {
            Event::TurnFinished { run_id } => run_id,
            other => panic!("expected turn_finished, got {other:?}"),
        }
    }

    fn settled_run(observation: &Observation) -> (&str, Vec<(&str, &ReceiptFile)>) {
        match &observation.event {
            Event::WorkSettled { run_id, receipts } => (
                run_id,
                receipts
                    .iter()
                    .map(|r| (r.run_id.as_str(), &r.receipt))
                    .collect(),
            ),
            other => panic!("expected a settle, got {other:?}"),
        }
    }

    /// After `turn_finished`, one held wait; nothing settles or reads a receipt while it is
    /// held, a second `turn_finished` opens no second wait, a timed-out wait is asked again,
    /// and the settled answer relays exactly one settle with the receipts on disk then. A
    /// reconnect that replays the end event relays no second settle, and the abandoned wait
    /// closes its MCP session.
    #[tokio::test]
    async fn a_held_wait_relays_one_settle_after_the_work_settles() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, reads, _relay) = relay(&conn, disk(&["r1", "r2"]), MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "r1");
        assert_eq!(finished_run(&next(&mut seen).await), "r1");
        let wait = next(&mut conn.waits).await;
        assert_eq!(
            wait.arguments,
            json!({"threadId": "t1", "untilDelegatedWorkSettled": true, "timeoutMs": 3_600_000})
        );

        // The wake's run ends while the wait is held: relayed, no second wait. A delegated
        // child's end opens none; another thread's end opens its own.
        ended(&stream, "t1", "r2");
        ended(&stream, "delegated-1", "c1");
        ended(&stream, "t2", "x1");
        for run in ["r2", "c1", "x1"] {
            assert_eq!(finished_run(&next(&mut seen).await), run);
        }
        let other = next(&mut conn.waits).await;
        assert_eq!(other.arguments["threadId"], "t2");
        assert!(
            reads.lock().unwrap().is_empty(),
            "no receipt while the work goes on"
        );

        // Conn's limit: asked again on the same MCP session, nothing relayed.
        wait.reply.send(timed_out()).unwrap();
        let again = next(&mut conn.waits).await;
        assert_eq!(again.arguments["threadId"], "t1");
        assert!(seen.try_recv().is_err());

        again.reply.send(settled("r2")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(settle.event_id, "t1:work_settled:r2");
        assert_eq!(settle.thread_id, "t1");
        let present = |run: &str| ReceiptFile::Present(format!("receipt of {run}"));
        let (r2, r1) = (present("r2"), present("r1"));
        assert_eq!(settled_run(&settle), ("r2", vec![("r2", &r2), ("r1", &r1)]));
        assert_eq!(*reads.lock().unwrap(), ["r2", "r1"]);

        // The stream drops, abandoning t2's held wait: its MCP session is closed. The replay
        // of t1's end opens no wait and relays nothing again.
        // t1's finished wait closed its MCP session.
        reaches(&conn.calls.closed, 1).await;
        drop(stream);
        let stream = next(&mut conn.streams).await;
        reaches(&conn.calls.closed, 2).await;
        drop(other);
        ended(&stream, "t1", "r2");
        synchronized(&stream);
        ended(&stream, "t3", "z1");
        let fresh = next(&mut conn.waits).await;
        assert_eq!(fresh.arguments["threadId"], "t3");
        assert_eq!(finished_run(&next(&mut seen).await), "z1");
        assert!(seen.try_recv().is_err(), "no second settle for r2");
        assert!(conn.waits.try_recv().is_err(), "no wait for t1");
        task.abort();
    }

    /// Conn refuses the wait for good: the thread gets a refusal for that end. A dropped wait
    /// is opened again with the stream. A session refused right after it was issued for the
    /// refused wait is a refusal.
    #[tokio::test]
    async fn a_refused_wait_is_relayed_and_a_dropped_one_is_asked_again() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, relay) = relay(&conn, disk(&[]), MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "r1");
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send((
                StatusCode::OK,
                json!({"isError": true, "content": [{"type": "text", "text": "Unknown tool:\nconn_thread_wait"}]}),
            ))
            .unwrap();
        let refused = next(&mut seen).await;
        assert_eq!(refused.thread_id, "t1");
        assert_eq!(refused.event_id, "t1:wait_refused:t1:turn_finished:r1");
        assert_eq!(
            refused.event,
            Event::WaitRefused {
                run_id: "r1".into(),
                message: "Conn Server refused to report when the agent's work settles: Unknown tool: conn_thread_wait".into()
            }
        );

        // A dropped wait: the stream reconnects and the replay opens the wait again.
        ended(&stream, "t2", "x1");
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send(status(StatusCode::BAD_GATEWAY))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(
            *relay.instances.sessions.lock().unwrap(),
            1,
            "the same session"
        );
        ended(&stream, "t2", "x1");
        synchronized(&stream);
        let again = next(&mut conn.waits).await;
        assert_eq!(again.arguments["threadId"], "t2");

        // Conn refuses the session: a new one, and the wait at once on it. Refused again
        // before any wait is answered on it: a refusal, for that end.
        again.reply.send(status(StatusCode::UNAUTHORIZED)).unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(
            *relay.instances.sessions.lock().unwrap(),
            2,
            "a new session"
        );
        let fresh = next(&mut conn.waits).await;
        assert_eq!(fresh.arguments["threadId"], "t2");
        fresh.reply.send(status(StatusCode::FORBIDDEN)).unwrap();
        let refused = next(&mut seen).await;
        assert!(
            matches!(&refused.event, Event::WaitRefused { run_id, message }
                if run_id == "x1" && message.contains("HTTP 401 or 403")),
            "{refused:?}"
        );
        assert_eq!(refused.thread_id, "t2");
        drop(stream);
        task.abort();
    }

    /// An expired session is renewed every time it expires, also after a reconnect for another
    /// reason on the renewed session: the turn end after it settles, never a refusal.
    #[tokio::test]
    async fn an_expired_session_is_renewed_each_time_it_expires() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, relay) = relay(&conn, disk(&[]), MAX_WAITS);
        let sessions = || *relay.instances.sessions.lock().unwrap();
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "r1");
        next(&mut seen).await;
        // (1) The token expired: a new session, and the refused wait is asked again on it.
        next(&mut conn.waits)
            .await
            .reply
            .send(status(StatusCode::UNAUTHORIZED))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(sessions(), 2);
        synchronized(&stream);
        let renewed = next(&mut conn.waits).await;
        assert_eq!(renewed.arguments["threadId"], "t1");
        renewed.reply.send(settled("r1")).unwrap();
        assert_eq!(settled_run(&next(&mut seen).await).0, "r1");

        // (2) A reconnect for another reason keeps the session.
        ended(&stream, "t2", "x1");
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send(status(StatusCode::BAD_GATEWAY))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(sessions(), 2, "the same session");
        synchronized(&stream);

        // (3) That session expires too; the next turn end is refused once, then settles.
        ended(&stream, "t3", "z1");
        next(&mut seen).await;
        let expired = next(&mut conn.waits).await;
        assert_eq!(expired.arguments["threadId"], "t3");
        expired
            .reply
            .send(status(StatusCode::UNAUTHORIZED))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(sessions(), 3, "renewed again");
        synchronized(&stream);
        let asked = next(&mut conn.waits).await;
        assert_eq!(asked.arguments["threadId"], "t3");
        asked.reply.send(settled("z1")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(settle.thread_id, "t3");
        assert_eq!(settled_run(&settle).0, "z1");

        drop(stream);
        task.abort();
    }

    /// The relay restarts while the accepted run's wake runs: Conn's replay shows only the
    /// wake, but the settle still carries the accepted run's receipt, read from disk.
    #[tokio::test]
    async fn a_relay_restart_keeps_the_accepted_runs_receipt() {
        let mut conn = fake_conn::start().await;
        let files = disk(&["run:t1:1"]);
        let (first, mut seen, _, _relay) = relay(&conn, files.clone(), MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "run:t1:1");
        assert_eq!(finished_run(&next(&mut seen).await), "run:t1:1");
        let held = next(&mut conn.waits).await;
        first.abort();
        drop((held, stream));

        let (second, mut seen, _, _relay) = relay(&conn, files, MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        // The replay: the wake runs, so no end event of the accepted run.
        frame(
            &stream,
            "t1:turn_started:run:t1:2",
            "turn_started",
            "t1",
            json!({"runId": "run:t1:2"}),
        );
        synchronized(&stream);
        ended(&stream, "t1", "run:t1:2");
        assert_eq!(finished_run(&next(&mut seen).await), "run:t1:2");
        next(&mut conn.waits)
            .await
            .reply
            .send(settled("run:t1:2"))
            .unwrap();
        let settle = next(&mut seen).await;
        let receipt = ReceiptFile::Present("receipt of run:t1:1".into());
        assert_eq!(
            settled_run(&settle),
            ("run:t1:2", vec![("run:t1:1", &receipt)])
        );
        second.abort();
    }

    /// Conn evicted the MCP session (HTTP 404) after a wait it answered: a new MCP session
    /// asks again. A 404 on a session just opened is a refusal.
    #[tokio::test]
    async fn an_evicted_mcp_session_is_opened_again() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, _relay) = relay(&conn, disk(&[]), MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "r1");
        next(&mut seen).await;
        next(&mut conn.waits).await.reply.send(timed_out()).unwrap();
        assert_eq!(conn.calls.opened.load(Ordering::SeqCst), 1);
        next(&mut conn.waits)
            .await
            .reply
            .send(status(StatusCode::NOT_FOUND))
            .unwrap();
        let again = next(&mut conn.waits).await;
        assert_eq!(
            conn.calls.opened.load(Ordering::SeqCst),
            2,
            "a new MCP session"
        );
        again.reply.send(settled("r1")).unwrap();
        assert_eq!(settled_run(&next(&mut seen).await).0, "r1");

        ended(&stream, "t2", "x1");
        next(&mut seen).await;
        next(&mut conn.waits)
            .await
            .reply
            .send(status(StatusCode::NOT_FOUND))
            .unwrap();
        let refused = next(&mut seen).await;
        assert!(
            matches!(&refused.event, Event::WaitRefused { run_id, message }
                if run_id == "x1" && message.contains("HTTP 404")),
            "{refused:?}"
        );
        task.abort();
    }

    /// With every wait slot taken, a turn end waits for a free slot: never dropped.
    #[tokio::test]
    async fn a_turn_end_past_the_wait_limit_waits_for_a_slot() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, _relay) = relay(&conn, disk(&[]), 1);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "r1");
        ended(&stream, "t2", "x1");
        next(&mut seen).await;
        next(&mut seen).await;
        let first = next(&mut conn.waits).await;
        assert_eq!(first.arguments["threadId"], "t1");
        assert!(conn.waits.try_recv().is_err(), "no slot for t2 yet");
        first.reply.send(settled("r1")).unwrap();
        assert_eq!(settled_run(&next(&mut seen).await).0, "r1");
        let second = next(&mut conn.waits).await;
        assert_eq!(second.arguments["threadId"], "t2");
        second.reply.send(settled("x1")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(
            (settle.thread_id.as_str(), settled_run(&settle).0),
            ("t2", "x1")
        );
        task.abort();
    }

    /// A wait opened after R1 failed is answered "settled, result R2" before the stream
    /// delivers R2's end: the end goes out first, then exactly one settle, also when the wait
    /// R2's end opens is answered the same.
    #[tokio::test]
    async fn a_settle_answered_before_its_runs_end_follows_the_end() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _, _relay) = relay(&conn, disk(&["run:t1:2"]), MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        frame(
            &stream,
            "t1:turn_failed:run:t1:1",
            "turn_failed",
            "t1",
            json!({"runId": "run:t1:1", "errorClass": "provider", "errorCode": null}),
        );
        assert!(matches!(
            next(&mut seen).await.event,
            Event::TurnFailed { .. }
        ));
        let held = next(&mut conn.waits).await;
        held.reply.send(settled("run:t1:2")).unwrap();
        // Conn answered first: nothing goes out before R2's end.
        reaches(&conn.calls.closed, 1).await;
        assert!(seen.try_recv().is_err(), "no settle before its run's end");
        ended(&stream, "t1", "run:t1:2");
        assert_eq!(finished_run(&next(&mut seen).await), "run:t1:2");
        let settle = next(&mut seen).await;
        assert_eq!(settle.event_id, "t1:work_settled:run:t1:2");
        let receipt = ReceiptFile::Present("receipt of run:t1:2".into());
        assert_eq!(
            settled_run(&settle),
            ("run:t1:2", vec![("run:t1:2", &receipt)])
        );
        // R2's end opens a wait too; Conn answers R2 again; nothing more goes out.
        next(&mut conn.waits)
            .await
            .reply
            .send(settled("run:t1:2"))
            .unwrap();
        ended(&stream, "t2", "x1");
        assert_eq!(finished_run(&next(&mut seen).await), "x1");
        assert!(seen.try_recv().is_err(), "exactly one settle");
        task.abort();
    }

    /// Receipts that cannot be listed are tried once more; failing again, the task shows the
    /// failure with its error, and the relay stops asking for that settle. Failing once, the
    /// settle goes out as usual.
    #[tokio::test]
    async fn receipts_that_cannot_be_listed_show_on_the_task() {
        for (failures, settles) in [(2, false), (1, true)] {
            let mut conn = fake_conn::start().await;
            let (task, mut seen, _, relay) = relay(&conn, disk(&["r1"]), MAX_WAITS);
            *relay.instances.list_failures.lock().unwrap() = failures;
            let stream = next(&mut conn.streams).await;
            synchronized(&stream);
            ended(&stream, "t1", "r1");
            next(&mut seen).await;
            next(&mut conn.waits)
                .await
                .reply
                .send(settled("r1"))
                .unwrap();
            let answer = next(&mut seen).await;
            if settles {
                assert_eq!(settled_run(&answer).0, "r1");
            } else {
                assert!(
                    matches!(&answer.event, Event::WaitRefused { run_id, message }
                        if run_id == "r1" && message.ends_with("ls: cannot open directory: Permission denied")),
                    "{answer:?}"
                );
            }
            // No reconnect and no further listing for that settle.
            ended(&stream, "t2", "x1");
            assert_eq!(finished_run(&next(&mut seen).await), "x1");
            assert!(seen.try_recv().is_err());
            assert_eq!(*relay.instances.sessions.lock().unwrap(), 1);
            drop(stream);
            task.abort();
        }
    }

    /// The receipts a settle reads: this thread's runs newest first, then the rest.
    #[test]
    fn a_settle_reads_its_threads_newest_receipts_first() {
        let files = ["run:t1:2", "run:t2:9", "other", "run:t1:10", "run:t1:1"]
            .map(str::to_owned)
            .to_vec();
        assert_eq!(
            receipt_order("t1", &[], files),
            ["run:t1:10", "run:t1:2", "run:t1:1", "run:t2:9", "other"]
        );
        let many = (0..SETTLED_RECEIPTS + 4)
            .map(|n| format!("run:t1:{n}"))
            .collect();
        let read = receipt_order("t1", &[], many);
        assert_eq!(read.len(), SETTLED_RECEIPTS);
        assert_eq!(read[0], format!("run:t1:{}", SETTLED_RECEIPTS + 3));
    }

    /// Handoff IDs (time-ordered UUIDs) are read before other threads' runs, newest first, so a folder with
    /// many old receipts never pushes the current dispatch's receipt past the cap.
    #[test]
    fn a_settle_reads_handoff_receipts_newest_first_after_its_threads_runs() {
        let old = "019b2000-0000-7000-8000-000000000001";
        let new = "019b2000-0001-7000-8000-000000000001";
        let files = [
            "other",
            "run:t2:9",
            old,
            "run:t1:3",
            new,
            "019B2000-0002-7000-8000-000000000001",
        ]
        .map(str::to_owned)
        .to_vec();
        assert_eq!(
            receipt_order("t1", &[], files),
            [
                "run:t1:3",
                new,
                old,
                "run:t2:9",
                "other",
                "019B2000-0002-7000-8000-000000000001"
            ]
        );
        let mut many: Vec<String> = (0..SETTLED_RECEIPTS * 2)
            .map(|n| format!("run:t2:{n}"))
            .collect();
        many.push(new.into());
        assert_eq!(receipt_order("t1", &[], many)[0], new);
    }

    /// A guest whose receipts folder holds `files`: name and content.
    struct Files(Vec<(String, String)>);

    impl Instances for Files {
        async fn session(&self, _: u64, _: Access) -> Result<Session, String> {
            Err("no session".into())
        }

        async fn receipt(&self, _: u64, run: &str) -> ReceiptFile {
            self.0
                .iter()
                .find(|(name, _)| name == run)
                .map_or(ReceiptFile::Missing, |(_, text)| {
                    ReceiptFile::Present(text.clone())
                })
        }

        async fn receipt_names(&self, _: u64) -> Result<Vec<String>, String> {
            Ok(self.0.iter().map(|(name, _)| name.clone()).collect())
        }
    }

    fn v4(n: usize) -> String {
        format!("ffffffff-ffff-4fff-bfff-{n:012}")
    }

    const ACTIVE_V7: &str = "019b2000-0009-7000-8000-000000000001";
    /// A handoff ID a `task:turn` caller supplied: a v4 UUID that sorts before every other.
    const CALLER_V4: &str = "00000000-0000-4000-8000-000000000001";

    /// A thread with more of its own legacy run receipts than the cap still reads the current handoff receipt: first
    /// when this relay recorded it, and within the cap when it did not.
    #[test]
    fn many_legacy_runs_of_the_thread_never_push_out_its_handoff_receipt() {
        let mut files: Vec<String> = (0..SETTLED_RECEIPTS * 2)
            .map(|n| format!("run:t1:{n}"))
            .collect();
        files.push(ACTIVE_V7.into());
        files.push(CALLER_V4.into());
        let order = receipt_order("t1", &[CALLER_V4.into(), ACTIVE_V7.into()], files.clone());
        assert_eq!(order[..2], [CALLER_V4, ACTIVE_V7]);
        assert_eq!(order.len(), SETTLED_RECEIPTS);

        let unrecorded = receipt_order("t1", &[], files);
        assert_eq!(unrecorded.len(), SETTLED_RECEIPTS);
        assert_eq!(unrecorded[SETTLED_RECEIPTS / 2], ACTIVE_V7);
        assert_eq!(
            unrecorded[0],
            format!("run:t1:{}", SETTLED_RECEIPTS * 2 - 1)
        );
    }

    /// Lexicographically larger v4 UUIDs (a caller's `task:turn` IDs) never push out a newer v7 handoff receipt, and a
    /// caller's v4 ID this relay prompted with comes first.
    #[test]
    fn larger_v4_uuids_never_push_out_a_v7_or_a_recorded_caller_handoff() {
        let mut files: Vec<String> = (0..SETTLED_RECEIPTS * 2).map(v4).collect();
        files.push(ACTIVE_V7.into());
        files.push(CALLER_V4.into());
        let order = receipt_order("t1", &[CALLER_V4.into()], files.clone());
        assert_eq!(order[..2], [CALLER_V4, ACTIVE_V7]);
        assert_eq!(order[2], v4(SETTLED_RECEIPTS * 2 - 1));
        assert_eq!(receipt_order("t1", &[], files)[0], ACTIVE_V7);
    }

    /// Old large receipts fill the 768 KiB a settle carries; the active handoff receipt is still read, and a small
    /// receipt after a skipped large one still fits.
    #[tokio::test]
    async fn the_byte_cap_never_drops_the_active_handoff_receipt() {
        let large = "x".repeat(MAX_RECEIPT_BYTES);
        let mut files: Vec<(String, String)> = (0..8)
            .map(|n| (format!("run:t1:{n}"), large.clone()))
            .collect();
        files.push((CALLER_V4.into(), "{\"active\": true}".into()));
        files.push(("small".into(), "{}".into()));
        let guest = Files(files);
        let names = guest.receipt_names(7).await.unwrap();
        let read = read_receipts(&guest, 7, "t1", &[CALLER_V4.into()], names).await;

        assert_eq!(read[0].run_id, CALLER_V4);
        assert_eq!(
            read[0].receipt,
            ReceiptFile::Present("{\"active\": true}".into())
        );
        let bytes: usize = read
            .iter()
            .map(|r| match &r.receipt {
                ReceiptFile::Present(text) => text.len(),
                _ => 0,
            })
            .sum();
        assert!(bytes <= SETTLED_BYTES, "{bytes}");
        assert_eq!(
            read.iter()
                .filter(|r| r.run_id.starts_with("run:t1:"))
                .count(),
            SETTLED_BYTES / MAX_RECEIPT_BYTES - 1
        );
        assert!(read.iter().any(|r| r.run_id == "small"));
    }

    /// The handoff IDs a relay prompted with outlive it: the next relay on the same state file reads that receipt
    /// first.
    #[tokio::test]
    async fn a_restarted_relay_still_reads_the_active_handoff_receipt_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conn-handoffs.json");
        let mut files: Vec<(String, String)> = (0..SETTLED_RECEIPTS * 2)
            .map(|n| (v4(n), "{}".into()))
            .collect();
        files.push((CALLER_V4.into(), "{\"active\": true}".into()));
        let before = Relay::new(Files(files.clone()), "/srv/workspace")
            .unwrap()
            .with_handoffs(path.clone());
        before.handoffs.record(7, "t1", CALLER_V4);
        drop(before);

        let after = Relay::new(Files(files), "/srv/workspace")
            .unwrap()
            .with_handoffs(path);
        let priority = after.handoffs.of(7, "t1");
        assert_eq!(priority, [CALLER_V4]);
        let names = after.instances.receipt_names(7).await.unwrap();
        let read = read_receipts(&after.instances, 7, "t1", &priority, names).await;
        assert_eq!(read[0].run_id, CALLER_V4);
        assert_eq!(read.len(), SETTLED_RECEIPTS);
    }

    /// The JSON of a settle of thread `t1` carrying `receipts`, as the publisher sends it.
    fn settle_payload(receipts: Vec<RunReceipt>) -> Vec<u8> {
        serde_json::to_vec(&Observation {
            instance_id: 7,
            event_id: "t1:work_settled:run:t1:9".into(),
            thread_id: "t1".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: Utc::now(),
            initial: false,
            event: Event::WorkSettled {
                run_id: "run:t1:9".into(),
                receipts,
            },
        })
        .unwrap()
    }

    /// NUL-filled text takes six times its size as JSON: the budget counts the encoded bytes, so a settle with the
    /// active receipt and two such files still fits one NATS message, the active receipt first.
    #[tokio::test]
    async fn escaped_receipts_are_budgeted_as_encoded_and_the_active_one_is_kept() {
        let nul = "\0".repeat(100 * 1024);
        let active = "{\"active\": true}".to_owned();
        let guest = Files(vec![
            ("run:t1:1".into(), nul.clone()),
            ("run:t1:2".into(), nul),
            (CALLER_V4.into(), active.clone()),
        ]);
        let names = guest.receipt_names(7).await.unwrap();
        let read = read_receipts(&guest, 7, "t1", &[CALLER_V4.into()], names).await;
        assert_eq!(read[0].run_id, CALLER_V4);
        assert_eq!(read[0].receipt, ReceiptFile::Present(active));
        assert_eq!(
            read.len(),
            2,
            "one NUL-filled file fits, the second does not"
        );
        let payload = settle_payload(read);
        assert!(payload.len() < 1024 * 1024 - 64 * 1024, "{}", payload.len());
    }

    /// An active receipt that alone cannot fit once encoded (128 KiB of NUL) is relayed as invalid, never as a
    /// message over 1 MiB, and never silently dropped.
    #[tokio::test]
    async fn an_active_receipt_too_large_once_encoded_is_relayed_as_invalid() {
        let guest = Files(vec![
            (CALLER_V4.into(), "\0".repeat(MAX_RECEIPT_BYTES)),
            ("run:t1:1".into(), "{}".into()),
        ]);
        let names = guest.receipt_names(7).await.unwrap();
        let read = read_receipts(&guest, 7, "t1", &[CALLER_V4.into()], names).await;
        assert_eq!(read[0].run_id, CALLER_V4);
        assert_eq!(read[0].receipt, ReceiptFile::Invalid);
        assert_eq!(read[1].receipt, ReceiptFile::Present("{}".into()));
        assert!(settle_payload(read).len() < 1024 * 1024 - 64 * 1024);
    }

    /// A Conn Server that launches the thread and then fails the prompt's send, as one whose answer is lost after it
    /// accepted the prompt.
    struct Launching {
        origin: String,
    }

    impl Instances for Launching {
        async fn session(&self, _: u64, access: Access) -> Result<Session, String> {
            assert!(matches!(access, Access::Prompt));
            Ok(Session::new(
                self.origin.clone(),
                zeroize::Zeroizing::new("prompt-token".into()),
            ))
        }

        async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
            ReceiptFile::Missing
        }

        async fn receipt_names(&self, _: u64) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
    }

    async fn launching_conn() -> String {
        use axum::{Json, Router, body::Body, response::IntoResponse as _};

        async fn mcp(Json(request): Json<serde_json::Value>) -> axum::response::Response {
            let tool = |content: serde_json::Value| {
                Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": false, "structuredContent": content}}))
                    .into_response()
            };
            match (
                request["method"].as_str(),
                request["params"]["name"].as_str(),
            ) {
                (Some("initialize"), _) => axum::response::Response::builder()
                    .header("mcp-session-id", "prompt-mcp")
                    .body(Body::empty())
                    .unwrap(),
                (Some("notifications/initialized"), _) => StatusCode::ACCEPTED.into_response(),
                (_, Some("conn_project_list")) => tool(json!({
                    "projects": [{"id": "project-1", "workspaceRoot": "/srv/workspace"}],
                    "nextCursor": null
                })),
                // A current Conn Server: it checked the selection and saved it without `exact`.
                (_, Some("conn_thread_launch")) => tool(json!({
                    "threadId": "thread-new",
                    "modelSelection": {"instanceId": "codex", "model": "gpt", "options": []}
                })),
                _ => StatusCode::BAD_GATEWAY.into_response(),
            }
        }

        let router = Router::new().route(
            "/mcp",
            axum::routing::post(mcp).delete(|| async { StatusCode::NO_CONTENT }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        origin
    }

    /// The handoff ID of a prompt on a new thread is kept as soon as the launch names the thread, before the send: a
    /// send whose answer is lost leaves it on disk and first for that thread's settle.
    #[tokio::test]
    async fn a_new_threads_handoff_is_kept_before_the_send() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conn-handoffs.json");
        let origin = launching_conn().await;
        let relay = Relay::new(Launching { origin }, "/srv/workspace")
            .unwrap()
            .with_handoffs(path.clone());
        let request_id = uuid::Uuid::now_v7();
        let refused = relay
            .task_turn(TaskTurn {
                instance_id: 7,
                request_id,
                target: orbit_proto::rpc::TaskTurnTarget::New {
                    title: "Work".into(),
                    model: orbit_proto::rpc::TaskTurnModel {
                        instance_id: "codex".into(),
                        model: "gpt".into(),
                        effort: None,
                    },
                },
                prompt: format!("Go.\n~/.orbit/orbit-receipt {request_id} <<'EOF'"),
            })
            .await
            .unwrap_err();
        assert!(refused.starts_with("conn.request_failed"), "{refused}");

        let handoff = request_id.to_string();
        assert_eq!(relay.handoffs.of(7, "thread-new"), [handoff.as_str()]);
        let kept = Handoffs::open(path).of(7, "thread-new");
        assert_eq!(kept, [handoff.as_str()]);
        let mut files: Vec<String> = (0..SETTLED_RECEIPTS * 2).map(v4).collect();
        files.push(handoff.clone());
        assert_eq!(receipt_order("thread-new", &kept, files)[0], handoff);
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

    #[test]
    fn run_ids_are_single_receipt_filename_components() {
        assert!(file_id("run:mcp:launch:task:3"));
        for malformed in [
            "",
            "..",
            "../receipt",
            "run:/etc/hosts",
            "run:with\nnewline",
        ] {
            assert!(!file_id(malformed));
        }
    }
}
