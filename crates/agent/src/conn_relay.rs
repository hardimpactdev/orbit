//! Follows Conn's sidecar stream and forwards its observations to the Hub.
//!
//! [`Relay::follow`] does so over NATS, which stores each observation. [`Relay::follow_bus`] does so over the message bus,
//! which stores nothing: it tells what is true of each chat now ([`chats`]). The Linux agent does once it is
//! on the bus.

mod bus;
#[cfg(test)]
mod bus_tests;
mod chats;
#[cfg(test)]
mod delivery_tests;
mod history;
mod http;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use async_nats::jetstream;
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use orbit_proto::conn::{
    self, Event, Inventory, Observation, ReceiptFile, Standing, TurnFailureReason, Work,
};
use orbit_proto::instance::AgentHomeFile;
use orbit_proto::rpc::{
    AnnotationDeliver, AnnotationDeliverReply, ModelCatalogDeliver, ModelCatalogReply,
    TASK_RECEIPT_FILES_FAILED, TaskDeliver, TaskDeliverReply, TaskHistory, TaskHistoryReply,
    TaskMetrics, TaskMetricsReply, TaskOwnerThread, TaskOwnerThreadReply, TaskReceipt, TaskTurn,
    TaskTurnReply, TaskWork,
};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task::JoinSet;

pub use history::OVERSIZED as HISTORY_OVERSIZED;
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

/// Waits until `state` advances to a connected transition (`(_, true)`). Never returns once the sender is dropped.
pub async fn wait_for_connect(state: &mut watch::Receiver<(u64, bool)>) {
    while state.changed().await.is_ok() {
        let (_, connected) = *state.borrow();
        if connected {
            return;
        }
    }
    std::future::pending().await
}

/// Hub's call budget includes opening the prompt session.
const PROMPT_DEADLINE: Duration = Duration::from_secs(45);
const DELIVERY_UNAVAILABLE: &str = "conn.unavailable: Conn could not deliver the annotation";
const OWNER_THREAD_UNAVAILABLE: &str =
    "conn.unavailable: Conn could not create the task owner thread";
const TASK_UNAVAILABLE: &str = "conn.unavailable: Conn could not take the task event";
const CATALOG_UNAVAILABLE: &str = "conn.unavailable: Conn did not acknowledge the model catalog";
const PERMISSION_DENIED: &str = "conn.unavailable: permission_denied (EPERM/EACCES) opening a Conn session. Check agent access to the Conn state directory and Full Disk Access on macOS.";
const ENVIRONMENT_MISMATCH: &str = "conn.environment_mismatch: Conn serves another environment";

const RETRY: Duration = Duration::from_secs(2);
const SEEN_EVENTS: usize = 4096;
/// Ended runs remembered per thread, at most.
const ENDED_RUNS: usize = 16;
/// Settle waits one Instance's stream holds open at once, at most: one per thread.
const MAX_WAITS: usize = 64;
/// Threads whose answered end event is remembered, at most.
const ANSWERED: usize = 1024;
const MAX_SNAPSHOT_EVENTS: usize = 16_384;
/// The whole of one `task.work` call: the session and Conn Server's read of up to 32 checkouts.
const WORK_DEADLINE: Duration = Duration::from_secs(20);
/// How long a Conn Server may not answer before nobody can tell how its chats stand. A restart takes less.
const GONE: Duration = Duration::from_secs(10);
/// The first pause after an observation that the Hub did not take over the message bus. The Hub drops one that its extensions
/// refused five times, and what they wait for, such as a task's lock, can take a minute.
const BUS_PAUSE: Duration = Duration::from_secs(5);
pub use orbit_proto::conn::MAX_RECEIPT_BYTES;

/// Agent-local access to a task Instance.
pub trait Instances: Send + Sync + 'static {
    fn session(
        &self,
        instance: u64,
        access: Access,
    ) -> impl Future<Output = Result<Session, String>> + Send;
    /// Makes `files` current under the task agent user's home by `deadline`, writing only what differs in bytes, mode or
    /// owner. Every path was checked with [`AgentHomeFile::valid_path`].
    fn sync_home_files(
        &self,
        instance: u64,
        files: Vec<AgentHomeFile>,
        deadline: Instant,
    ) -> impl Future<Output = Result<(), String>> + Send;
    /// Reads the receipt file named `handoff` in the task checkout's receipts folder.
    fn receipt(&self, instance: u64, handoff: &str) -> impl Future<Output = ReceiptFile> + Send;
}

/// Prompt sessions for Agent deliveries to running guests, including ordinary development Instances.
pub trait AnnotationSessions {
    fn annotation_session(
        &self,
        instance: u64,
    ) -> impl Future<Output = Result<Session, String>> + Send;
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
    /// [`GONE`].
    gone_after: Duration,
    /// [`BUS_PAUSE`].
    bus_pause: Duration,
}

impl<I> Relay<I> {
    pub fn new(instances: I, workspace: &'static str) -> Result<Self, reqwest::Error> {
        Ok(Self {
            instances,
            workspace,
            wait_slots: MAX_WAITS,
            gone_after: GONE,
            bus_pause: BUS_PAUSE,
            http: orbit_http::hardened_client(Duration::from_secs(5), Duration::from_secs(45))
                .build()?,
        })
    }

    async fn delivery_session(
        &self,
        instance_id: Option<u64>,
        environment: &str,
        host_prompt: impl FnOnce(&str) -> Result<Session, String> + Send + 'static,
        unavailable: &'static str,
    ) -> Result<Session, &'static str>
    where
        I: AnnotationSessions,
    {
        let session = match instance_id {
            Some(id) => self.instances.annotation_session(id).await,
            None => {
                let environment = environment.to_owned();
                tokio::task::spawn_blocking(move || host_prompt(&environment))
                    .await
                    .unwrap_or_else(|_| Err("host prompt worker stopped".into()))
            }
        }
        .map_err(|error| {
            use orbit_proto::conn_server::HostConnServerProblem as Problem;
            // Never emit discovery output, CLI arguments or a session token.
            let (problem, reason) = if error.starts_with("conn.environment_mismatch:") {
                ("environment_mismatch", ENVIRONMENT_MISMATCH)
            } else {
                match crate::conn_guest::host::problem(&error) {
                    Problem::PermissionDenied => ("permission_denied", PERMISSION_DENIED),
                    Problem::Missing => ("missing", "conn.unavailable: check the host Conn Server installation and environment-id"),
                    _ => ("unreachable", unavailable),
                }
            };
            tracing::warn!(environment_id = environment, instance_id, problem, reason, "Could not open Conn delivery session");
            reason
        })?;
        session
            .verify_environment(&self.http, environment, unavailable)
            .await
            .inspect_err(|reason| {
                tracing::warn!(
                    environment_id = environment,
                    instance_id,
                    reason,
                    "Could not verify Conn delivery environment"
                );
            })?;
        Ok(session)
    }

    /// Sends only public model metadata to a verified, already running Conn Server.
    pub async fn model_catalog_deliver(
        &self,
        call: ModelCatalogDeliver,
        host_prompt: impl FnOnce(&str) -> Result<Session, String> + Send + 'static,
    ) -> Result<ModelCatalogReply, String>
    where
        I: AnnotationSessions,
    {
        tokio::time::timeout(PROMPT_DEADLINE, async {
            let session = self
                .delivery_session(
                    call.instance_id,
                    &call.environment_id,
                    host_prompt,
                    CATALOG_UNAVAILABLE,
                )
                .await?;
            session.model_catalog(&self.http, &call).await
        })
        .await
        .map_err(|_| CATALOG_UNAVAILABLE)?
        .map_err(str::to_owned)
    }

    /// Forwards one delivery to the owning Conn Server. Only host deliveries run the
    /// blocking host Conn Server lookup. Instance sessions never start a container.
    pub async fn annotation_deliver(
        &self,
        call: AnnotationDeliver,
        host_prompt: impl FnOnce(&str) -> Result<Session, String> + Send + 'static,
    ) -> Result<AnnotationDeliverReply, String>
    where
        I: AnnotationSessions,
    {
        tokio::time::timeout(PROMPT_DEADLINE, async {
            let session = self
                .delivery_session(
                    call.instance_id,
                    &call.environment_id,
                    host_prompt,
                    DELIVERY_UNAVAILABLE,
                )
                .await?;
            session.deliver(&self.http, &call).await
        })
        .await
        .map_err(|_| DELIVERY_UNAVAILABLE)?
        .map_err(str::to_owned)
    }

    /// Verify the destination before sending the prompt session or any task data.
    pub async fn task_owner_thread(
        &self,
        call: TaskOwnerThread,
        host_prompt: impl FnOnce(&str) -> Result<Session, String> + Send + 'static,
    ) -> TaskOwnerThreadReply
    where
        I: AnnotationSessions,
    {
        tokio::time::timeout(PROMPT_DEADLINE, async {
            let session = self
                .delivery_session(
                    call.instance_id,
                    &call.environment_id,
                    host_prompt,
                    OWNER_THREAD_UNAVAILABLE,
                )
                .await?;
            Ok(session.create_owner_thread(&self.http, &call).await)
        })
        .await
        .unwrap_or(Err(OWNER_THREAD_UNAVAILABLE))
        .unwrap_or_else(owner_failure)
    }

    /// Forwards one task event to its owner thread's Conn Server, found as for [`Self::annotation_deliver`].
    pub async fn task_deliver(
        &self,
        call: TaskDeliver,
        host_prompt: impl FnOnce(&str) -> Result<Session, String> + Send + 'static,
    ) -> TaskDeliverReply
    where
        I: AnnotationSessions,
    {
        let sent = tokio::time::timeout(PROMPT_DEADLINE, async {
            let session = self
                .delivery_session(
                    call.instance_id,
                    &call.event.environment_id,
                    host_prompt,
                    TASK_UNAVAILABLE,
                )
                .await?;
            Ok::<_, &'static str>(session.deliver_task(&self.http, &call.event).await)
        })
        .await;
        match sent {
            Ok(Ok(reply)) => reply,
            Ok(Err(ENVIRONMENT_MISMATCH)) => permanent(ENVIRONMENT_MISMATCH),
            Ok(Err(error)) => retryable(error),
            Err(_) => retryable(TASK_UNAVAILABLE),
        }
    }
}

/// A `code: message` text as the parts of a task delivery's failure.
fn failure(text: &str) -> (String, String) {
    let (code, message) = text.split_once(": ").unwrap_or((text, ""));
    (code.to_owned(), message.to_owned())
}

fn owner_failure(text: &'static str) -> TaskOwnerThreadReply {
    let (code, message) = failure(text);
    if text == ENVIRONMENT_MISMATCH {
        TaskOwnerThreadReply::Permanent { code, message }
    } else {
        TaskOwnerThreadReply::Retryable { code, message }
    }
}

fn permanent(text: &'static str) -> TaskDeliverReply {
    let (code, message) = failure(text);
    TaskDeliverReply::Permanent { code, message }
}

fn retryable(text: &'static str) -> TaskDeliverReply {
    let (code, message) = failure(text);
    TaskDeliverReply::Retryable { code, message }
}

impl<I: Instances> Relay<I> {
    /// Makes the turn's home files current, then sends the prompt and returns when Conn accepts it. A turn whose files
    /// cannot be made current sends nothing.
    pub async fn task_turn(&self, mut call: TaskTurn) -> Result<TaskTurnReply, String> {
        // The Hub call expires before the NATS reply permission does.
        let deadline = Instant::now() + PROMPT_DEADLINE;
        let files = std::mem::take(&mut call.agent_home_files);
        self.sync_home_files(call.instance_id, files, deadline)
            .await
            .map_err(|error| format!("{TASK_RECEIPT_FILES_FAILED}: {error}"))?;
        tokio::time::timeout_at(deadline.into(), async {
            let session = self
                .instances
                .session(call.instance_id, Access::Prompt)
                .await?;
            session.turn(&self.http, self.workspace, call).await
        })
        .await
        .map_err(|_| "conn.timed_out: Conn did not acknowledge the prompt")?
    }

    async fn sync_home_files(
        &self,
        instance: u64,
        files: Vec<AgentHomeFile>,
        deadline: Instant,
    ) -> Result<(), String> {
        if files.is_empty() {
            return Ok(());
        }
        if !files
            .iter()
            .all(|file| AgentHomeFile::valid_path(&file.path))
        {
            return Err("a path is not a plain path under ~/.orbit".into());
        }
        tokio::time::timeout_at(
            deadline.into(),
            self.instances.sync_home_files(instance, files, deadline),
        )
        .await
        .map_err(|_| "timed out")?
    }

    /// Pulls thread metrics with a read-only sidecar session.
    pub async fn task_metrics(&self, call: TaskMetrics) -> Result<TaskMetricsReply, String> {
        if !file_id(&call.thread_id) {
            return Err("conn.invalid_thread: the thread ID is invalid".into());
        }
        if call.run_id.as_deref().is_some_and(|run| !file_id(run)) {
            return Err("conn.invalid_run: the run ID is invalid".into());
        }
        if call
            .base_commit
            .as_deref()
            .is_some_and(|base| orbit_proto::instance_check::Commit::parse(base).is_none())
        {
            return Err("conn.invalid_base: the base commit is not a full commit ID".into());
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
                call.run_id.as_deref(),
                call.base_commit.as_deref(),
                deadline.saturating_duration_since(tokio::time::Instant::now()),
            )
            .await)
    }

    /// Reads Conn Server's unsaved-work snapshot with a read-only sidecar session, within
    /// [`WORK_DEADLINE`]. It never starts or wakes the Instance: a parked one has no session and
    /// answers an error, which a caller must read as unknown work.
    pub async fn task_work(&self, call: TaskWork) -> Result<Work, String> {
        let deadline = tokio::time::Instant::now() + WORK_DEADLINE;
        let timed_out = "conn.timed_out: Conn did not answer the work request in time";
        tokio::time::timeout_at(deadline, async {
            let session = self
                .instances
                .session(call.instance_id, Access::Observe)
                .await?;
            session
                .work(
                    &self.http,
                    deadline.saturating_duration_since(tokio::time::Instant::now()),
                )
                .await
        })
        .await
        .map_err(|_| timed_out.to_owned())?
    }

    /// Reads one bounded page of a task thread's history with the observer session: its
    /// export, its delegated children or both, each from the call's cursor. One deadline
    /// covers the whole call, and the answer fits the reply budget.
    pub async fn task_history(&self, call: TaskHistory) -> Result<TaskHistoryReply, String> {
        let instance = call.instance_id;
        let plan = history::Plan::new(call)?;
        tokio::time::timeout(history::DEADLINE, async {
            let session = self.instances.session(instance, Access::Observe).await?;
            history::read(&session, &self.http, plan).await
        })
        .await
        .map_err(|_| "conn.timed_out: Conn did not answer the task history request in time")?
    }

    /// Reads the receipt the agent wrote under one handoff ID. The ID is a UUID, so its canonical form names one file
    /// in the checkout's receipts folder and never a path.
    pub async fn task_receipt(&self, call: TaskReceipt) -> Result<ReceiptFile, String> {
        let handoff = call.handoff.hyphenated().to_string();
        Ok(self.instances.receipt(call.instance_id, &handoff).await)
    }

    /// Reconcile the Hub's complete inventory on startup, invalidation and NATS reconnect.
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
        let mut workers = Workers::default();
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
                Ok(inventory) => workers.keep(inventory, |id| {
                    let relay = self.clone();
                    let publisher = publisher.clone();
                    async move { relay.relay_instance(id, &publisher).await }
                }),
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
                () = workers.ended() => {}
            }
        }
    }

    async fn relay_instance<O: Outbox>(&self, id: u64, publisher: &O) {
        let mut state = State::default();
        let mut session: Option<Observe> = None;
        // The next session replaces one Conn refused for a wait.
        let mut renewing = false;
        let mut delay = RETRY;
        // Since when the Conn Server does not answer.
        let mut gone: Option<Instant> = None;
        loop {
            if let Some(current) = &session {
                let mut sink = Sink {
                    id,
                    publisher,
                    state: &mut state,
                };
                let (synchronized, error) = self.stream(current, &mut sink).await;
                if synchronized {
                    delay = RETRY;
                }
                if !matches!(error, http::EventError::Unreachable) {
                    gone = None;
                } else if gone.get_or_insert_with(Instant::now).elapsed() >= self.gone_after {
                    publisher.unreachable();
                }
                publisher.commit();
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
        sink: &mut Sink<'_, O>,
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
        // How the runs in it stand that did not end.
        let mut runs = Vec::new();
        let end = loop {
            // A settle held for its run's end event goes out now that the end has.
            for (open, run) in std::mem::take(&mut sink.state.released) {
                sink.publish_settle(&open, run).await;
            }
            sink.publisher.commit();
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
                                let runs = std::mem::take(&mut runs);
                                sink.synchronize(initial, runs, event.occurred_at).await;
                            }
                        }
                        Notification::Thread(thread) => {
                            // A settle held for an interrupted run goes out, for the run ended.
                            if let WireKind::TurnInterrupted { run_id } = &thread.event {
                                sink.state.end_seen(&thread.thread_id, run_id);
                            }
                            let Some(observation) =
                                thread.observation(sink.id, event.event_id, event.occurred_at)
                            else {
                                continue;
                            };
                            if matches!(observation.event, Event::Current { .. }) {
                                if !O::RUNS {
                                    continue;
                                }
                                if snapshot.is_none() {
                                    sink.stands(observation).await;
                                } else if runs.len() == MAX_SNAPSHOT_EVENTS {
                                    break http::EventError::Disconnected;
                                } else {
                                    runs.push(observation);
                                }
                                continue;
                            }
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

fn goes_on(observation: &Observation) -> bool {
    let running = Standing::Running;
    matches!(observation.event, Event::Current { standing, .. } if standing == running)
}

/// The run an end event names.
fn ended_run(end: &Observation) -> &str {
    match &end.event {
        Event::TurnFinished { run_id }
        | Event::TurnFailed { run_id, .. }
        | Event::Current { run_id, .. } => run_id,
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

/// The workers that each follow one Instance.
#[derive(Default)]
struct Workers {
    tasks: JoinSet<()>,
    active: HashMap<u64, tokio::task::AbortHandle>,
}

impl Workers {
    /// Leaves one worker for each Instance of `inventory`: those that run stay, and `follow` starts the others.
    fn keep<F>(&mut self, inventory: Inventory, follow: impl Fn(u64) -> F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let wanted: HashSet<_> = inventory.instances.into_iter().collect();
        self.active.retain(|id, worker| {
            if wanted.contains(id) && !worker.is_finished() {
                return true;
            }
            worker.abort();
            false
        });
        for id in wanted {
            let tasks = &mut self.tasks;
            self.active
                .entry(id)
                .or_insert_with(|| tasks.spawn(follow(id)));
        }
    }

    /// Waits until one ended. Never returns without one.
    async fn ended(&mut self) {
        match self.tasks.join_next().await {
            Some(Err(error)) if !error.is_cancelled() => {
                tracing::warn!("Conn subscription worker ended");
            }
            Some(_) => {}
            None => std::future::pending().await,
        }
    }
}

/// Where a relay leaves its observations: the Hub's JetStream subject, or [`Chats`] for the message bus.
trait Outbox: Sync {
    /// Whether it also takes how a run stands that did not end ([`Event::Current`]).
    const RUNS: bool = false;

    fn publish(&self, observation: &Observation) -> impl Future<Output = ()> + Send;

    /// Conn told of all its chats, and `seen` are they, each with whether a run of it goes on.
    fn synchronized(&self, _seen: &HashMap<String, bool>) {}

    /// The Conn Server does not answer any more.
    fn unreachable(&self) {}

    /// Everything that was left here is true together now.
    fn commit(&self) {}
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
    /// Publishes `observation` until JetStream stored it. It carries no `Nats-Msg-Id`: JetStream drops a repeated id
    /// across the whole stream, so another node could suppress this observation by using its id first. A retry may store
    /// it twice; the extensions know a repeat by its content.
    async fn store(&self, observation: &Observation) {
        let payload = serde_json::to_vec(observation).expect("Conn observations serialize to JSON");
        let mut connection = self.connection.clone();
        loop {
            if connection.wait_for(|(_, online)| *online).await.is_err() {
                return;
            }
            let stored = async {
                self.js
                    .publish(self.subject.clone(), payload.clone().into())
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
    pending: OpenRequests,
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
        self.ends.get(thread).is_some_and(|ends| {
            ends.iter()
                .any(|end| end == run || conn::is_later_run(end, run))
        })
    }

    /// `run` ended on `thread`: a settle held for it is released.
    fn end_seen(&mut self, thread: &str, run: &str) {
        if self.ends.len() >= ANSWERED && !self.ends.contains_key(thread) {
            self.ends.clear();
        }
        let ends = self.ends.entry(thread.to_owned()).or_default();
        if !ends.iter().any(|end| end == run) {
            if ends.len() == ENDED_RUNS {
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

struct Sink<'a, O> {
    id: u64,
    publisher: &'a O,
    state: &'a mut State,
}

impl<O: Outbox> Sink<'_, O> {
    fn answer(&mut self, open: &Open) {
        if self.state.answered.len() >= ANSWERED {
            self.state.answered.clear();
        }
        self.state
            .answered
            .insert(open.end.thread_id.clone(), open.latest.clone());
    }

    /// The thread's work is settled with `run` as Conn's result: relay it once, after `run`'s
    /// end event. Its event ID names the result run, so a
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

    /// Relays the settle. The Tasks extension then reads the receipt it named.
    async fn publish_settle(&mut self, open: &Open, run: String) {
        let event_id = format!("{}:work_settled:{run}", open.end.thread_id);
        if self.state.ids.contains(&event_id) {
            return;
        }
        self.emit(Observation {
            event_id,
            occurred_at: Utc::now(),
            initial: false,
            event: Event::WorkSettled { run_id: run },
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

    /// [`Self::reconcile`], and then how the runs stand that did not end.
    async fn synchronize(
        &mut self,
        snapshot: Vec<Observation>,
        runs: Vec<Observation>,
        at: DateTime<Utc>,
    ) {
        let mut seen = HashMap::new();
        if O::RUNS {
            for observation in snapshot.iter().chain(&runs) {
                *seen.entry(observation.thread_id.clone()).or_default() |= goes_on(observation);
            }
        }
        self.reconcile(snapshot, at).await;
        for run in runs {
            self.stands(run).await;
        }
        self.publisher.synchronized(&seen);
    }

    /// A run goes on or was stopped, for an outbox with [`Outbox::RUNS`]. After a stop, as after an end, only Conn can say when
    /// nothing of the chat goes on.
    async fn stands(&mut self, run: Observation) {
        self.publisher.publish(&run).await;
        if !goes_on(&run) && !run.delegated {
            self.state.wanted.push(run);
        }
    }

    async fn reconcile(&mut self, snapshot: Vec<Observation>, at: DateTime<Utc>) {
        // Conn only reports current waits in the snapshot. Resolve stale requests before
        // forwarding new waits or terminal events, just as the live stream does.
        let cleared = self.state.pending.cleared(&snapshot, at);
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
        self.state.pending.observe(observation);
        self.state.ids.insert(id.clone());
        self.state.order.push_back(id);
        if self.state.order.len() > SEEN_EVENTS
            && let Some(expired) = self.state.order.pop_front()
        {
            self.state.ids.remove(&expired);
        }
    }
}

/// The requests each thread waits on: every open input and approval, in the order they
/// opened. A thread can wait on several at once, such as a question and an approval, and
/// each resolves on its own.
#[derive(Default)]
pub struct OpenRequests {
    threads: BTreeMap<String, Vec<Observation>>,
}

impl OpenRequests {
    /// Notes a relayed observation: a wait opens its request, and `input_resolved` closes it.
    /// Other events change nothing.
    pub fn observe(&mut self, observation: Observation) {
        if let Some(id) = pending(&observation.event) {
            let open = self
                .threads
                .entry(observation.thread_id.clone())
                .or_default();
            // A replayed wait replaces its earlier copy.
            open.retain(|old| pending(&old.event) != Some(id));
            open.push(observation);
        } else if let Event::Cleared { request_id } = &observation.event
            && let Some(open) = self.threads.get_mut(&observation.thread_id)
        {
            open.retain(|old| pending(&old.event) != Some(request_id.as_str()));
            if open.is_empty() {
                self.threads.remove(&observation.thread_id);
            }
        }
    }

    /// The request IDs `thread` waits on, oldest first.
    pub fn waiting(&self, thread: &str) -> Vec<&str> {
        self.threads
            .get(thread)
            .into_iter()
            .flatten()
            .filter_map(|open| pending(&open.event))
            .collect()
    }

    /// The `input_resolved` events for every open request that Conn's reconnect `snapshot`
    /// no longer reports, such as one answered while the relay was disconnected. Each
    /// request is resolved once: relaying the result through [`Self::observe`] closes it.
    pub fn cleared(&self, snapshot: &[Observation], at: DateTime<Utc>) -> Vec<Observation> {
        let still_waiting: HashSet<_> = snapshot
            .iter()
            .filter_map(|o| pending(&o.event).map(|id| (o.thread_id.as_str(), id)))
            .collect();
        self.threads
            .values()
            .flatten()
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
            .collect()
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
    /// Only for an outbox with [`Outbox::RUNS`].
    TurnStarted {
        run_id: String,
    },
    TurnFinished {
        run_id: String,
    },
    TurnFailed {
        run_id: String,
        error_class: Option<String>,
        error_code: Option<String>,
        /// Missing from an older Conn Server.
        #[serde(default)]
        error_reason: Option<TurnFailureReason>,
    },
    /// Only for an outbox with [`Outbox::RUNS`]; otherwise the relay only notes that the run ended.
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
        // Conn tells of the requests on their own.
        let stands = |run_id: String, standing| {
            file_id(&run_id).then_some(Event::Current {
                run_id,
                standing,
                requests: Vec::new(),
            })
        };
        let event = match self.event {
            WireKind::TurnFinished { run_id } => Event::TurnFinished { run_id },
            WireKind::TurnFailed {
                run_id,
                error_class,
                error_code,
                error_reason,
            } => Event::TurnFailed {
                run_id,
                error_class,
                error_code,
                error_reason,
            },
            // A wait names the run it belongs to. Conn announces it once the run is known, so
            // a wait without a valid run is dropped; its request is announced again later.
            WireKind::WaitingForInput {
                kind,
                run_id,
                request_id,
            } => {
                let run_id = Some(run_id.filter(|run| file_id(run))?);
                match kind {
                    WaitKind::Input => Event::Input { run_id, request_id },
                    WaitKind::Approval => Event::Approval { run_id, request_id },
                }
            }
            WireKind::InputResolved { request_id } => Event::Cleared { request_id },
            WireKind::TurnInterrupted { run_id } => stands(run_id, Standing::Stopped)?,
            WireKind::TurnStarted { run_id } => stands(run_id, Standing::Running)?,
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

    pub(super) mod fake_conn {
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
            router: Router,
            server: tokio::task::JoinHandle<()>,
        }

        fn serve(listener: tokio::net::TcpListener, router: Router) -> tokio::task::JoinHandle<()> {
            tokio::spawn(async move { axum::serve(listener, router).await.unwrap() })
        }

        impl Conn {
            /// Nothing listens there any more. The test ends the streams that are open.
            pub async fn stop(&mut self) {
                self.server.abort();
                let _ = (&mut self.server).await;
            }

            /// Listens again where it did before.
            pub async fn restart(&mut self) {
                let address = self.origin.strip_prefix("http://").unwrap();
                let listener = tokio::net::TcpListener::bind(address).await.unwrap();
                self.server = serve(listener, self.router.clone());
            }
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
            Conn {
                server: serve(listener, router.clone()),
                router,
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

        /// The guest: sessions numbered by issue.
        #[derive(Default)]
        pub struct Guest {
            pub origin: String,
            pub sessions: Mutex<u32>,
        }

        impl Instances for Guest {
            async fn sync_home_files(
                &self,
                _: u64,
                _: Vec<orbit_proto::instance::AgentHomeFile>,
                _: std::time::Instant,
            ) -> Result<(), String> {
                unreachable!("no turn is sent")
            }

            async fn session(&self, _: u64, access: Access) -> Result<Session, String> {
                assert!(matches!(access, Access::Observe));
                let mut n = self.sessions.lock().unwrap();
                *n += 1;
                Ok(Session::new(
                    self.origin.clone(),
                    zeroize::Zeroizing::new(format!("observe-{n}")),
                ))
            }

            async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
                unreachable!("following events reads no receipt")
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

    /// A running relay, its observations and the relay itself.
    type Running = (
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<Observation>,
        Arc<Relay<Guest>>,
    );

    /// A relay for Instance 7 of a fake Conn Server, with `slots` settle waits at most.
    fn relay(conn: &fake_conn::Conn, slots: usize) -> Running {
        let guest = Guest {
            origin: conn.origin.clone(),
            ..Guest::default()
        };
        let mut relay = Relay::new(guest, "/srv/workspace").unwrap();
        relay.wait_slots = slots;
        let relay = Arc::new(relay);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let running = relay.clone();
        let task = tokio::spawn(async move { running.relay_instance(7, &Collect(tx)).await });
        (task, rx, relay)
    }

    fn finished_run(observation: &Observation) -> &str {
        match &observation.event {
            Event::TurnFinished { run_id } => run_id,
            other => panic!("expected turn_finished, got {other:?}"),
        }
    }

    fn settled_run(observation: &Observation) -> &str {
        match &observation.event {
            Event::WorkSettled { run_id } => run_id,
            other => panic!("expected a settle, got {other:?}"),
        }
    }

    /// After `turn_finished`, one held wait; nothing settles while it is held, a second
    /// `turn_finished` opens no second wait, a timed-out wait is asked again, and the settled
    /// answer relays exactly one settle. A
    /// reconnect that replays the end event relays no second settle, and the abandoned wait
    /// closes its MCP session.
    #[tokio::test]
    async fn a_held_wait_relays_one_settle_after_the_work_settles() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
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

        // Conn's limit: asked again on the same MCP session, nothing relayed.
        wait.reply.send(timed_out()).unwrap();
        let again = next(&mut conn.waits).await;
        assert_eq!(again.arguments["threadId"], "t1");
        assert!(seen.try_recv().is_err());

        again.reply.send(settled("r2")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(settle.event_id, "t1:work_settled:r2");
        assert_eq!(settle.thread_id, "t1");
        assert_eq!(settled_run(&settle), "r2");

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
        ended(&stream, "third", "z1");
        let fresh = next(&mut conn.waits).await;
        assert_eq!(fresh.arguments["threadId"], "third");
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
        let (task, mut seen, relay) = relay(&conn, MAX_WAITS);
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
        let (task, mut seen, relay) = relay(&conn, MAX_WAITS);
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
        assert_eq!(settled_run(&next(&mut seen).await), "r1");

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
        ended(&stream, "third", "z1");
        next(&mut seen).await;
        let expired = next(&mut conn.waits).await;
        assert_eq!(expired.arguments["threadId"], "third");
        expired
            .reply
            .send(status(StatusCode::UNAUTHORIZED))
            .unwrap();
        let stream = next(&mut conn.streams).await;
        assert_eq!(sessions(), 3, "renewed again");
        synchronized(&stream);
        let asked = next(&mut conn.waits).await;
        assert_eq!(asked.arguments["threadId"], "third");
        asked.reply.send(settled("z1")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(settle.thread_id, "third");
        assert_eq!(settled_run(&settle), "z1");

        drop(stream);
        task.abort();
    }

    /// The relay restarts while the accepted run's wake runs: Conn's replay shows only the
    /// wake, and the settle after it is still relayed.
    #[tokio::test]
    async fn a_relay_restart_still_relays_the_wakes_settle() {
        let mut conn = fake_conn::start().await;
        let (first, mut seen, _relay) = relay(&conn, MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        ended(&stream, "t1", "run:t1:1");
        assert_eq!(finished_run(&next(&mut seen).await), "run:t1:1");
        let held = next(&mut conn.waits).await;
        first.abort();
        drop((held, stream));

        let (second, mut seen, _relay) = relay(&conn, MAX_WAITS);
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
        assert_eq!(settled_run(&next(&mut seen).await), "run:t1:2");
        second.abort();
    }

    /// `waiting_for_input` of `kind` for `request` on `thread`.
    fn waits(
        stream: &tokio::sync::mpsc::UnboundedSender<String>,
        thread: &str,
        kind: &str,
        request: &str,
    ) {
        frame(
            stream,
            &format!("{thread}:waiting_for_input:{request}"),
            "waiting_for_input",
            thread,
            json!({"kind": kind, "runId": format!("run:{thread}:1"), "requestId": request}),
        );
    }

    /// A thread waits on a question and an approval at once. The question is answered while
    /// the relay is disconnected: the reconnect relays its resolution once, the approval stays
    /// open, and a later reconnect resolves nothing again.
    #[tokio::test]
    async fn a_hidden_question_answered_while_disconnected_resolves_once() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        waits(&stream, "t1", "input", "q1");
        waits(&stream, "t1", "approval", "a1");
        assert_eq!(next(&mut seen).await.event_id, "t1:waiting_for_input:q1");
        assert_eq!(next(&mut seen).await.event_id, "t1:waiting_for_input:a1");
        drop(stream);

        // Conn's snapshot reports only the approval: the question was answered meanwhile.
        let stream = next(&mut conn.streams).await;
        waits(&stream, "t1", "approval", "a1");
        synchronized(&stream);
        let resolved = next(&mut seen).await;
        assert_eq!(resolved.event_id, "t1:input_resolved:q1");
        assert_eq!(
            resolved.event,
            Event::Cleared {
                request_id: "q1".into()
            }
        );
        waits(&stream, "t1", "input", "q2");
        assert_eq!(next(&mut seen).await.event_id, "t1:waiting_for_input:q2");
        drop(stream);

        let stream = next(&mut conn.streams).await;
        waits(&stream, "t1", "approval", "a1");
        waits(&stream, "t1", "input", "q2");
        synchronized(&stream);
        frame(
            &stream,
            "t1:input_resolved:a1",
            "input_resolved",
            "t1",
            json!({"requestId": "a1"}),
        );
        assert_eq!(next(&mut seen).await.event_id, "t1:input_resolved:a1");
        assert!(seen.try_recv().is_err());
        task.abort();
    }

    /// A wait that names no run, a blank one or an invalid one is not relayed; the same
    /// request is relayed once Conn announces it with its run. Two requests open at once
    /// resolve on their own, and a reconnect that replays them relays neither again.
    #[tokio::test]
    async fn a_wait_without_a_valid_run_is_dropped_until_its_run_is_known() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        for run in [
            json!(null),
            json!(""),
            json!("   "),
            json!("run 1"),
            json!("../r"),
        ] {
            frame(
                &stream,
                "t1:waiting_for_input:q1",
                "waiting_for_input",
                "t1",
                json!({"kind": "input", "runId": run, "requestId": "q1"}),
            );
        }
        frame(
            &stream,
            "t1:waiting_for_input:a1",
            "waiting_for_input",
            "t1",
            json!({"kind": "approval", "requestId": "a1"}),
        );
        waits(&stream, "t1", "input", "q1");
        waits(&stream, "t1", "approval", "a1");
        let question = next(&mut seen).await;
        assert_eq!(question.event_id, "t1:waiting_for_input:q1");
        assert_eq!(
            question.event,
            Event::Input {
                request_id: "q1".into(),
                run_id: Some("run:t1:1".into())
            }
        );
        let approval = next(&mut seen).await;
        assert_eq!(approval.event_id, "t1:waiting_for_input:a1");
        assert_eq!(
            approval.event,
            Event::Approval {
                request_id: "a1".into(),
                run_id: Some("run:t1:1".into())
            }
        );
        drop(stream);

        // The reconnect replays both: neither is relayed again, and each resolves alone.
        let stream = next(&mut conn.streams).await;
        waits(&stream, "t1", "input", "q1");
        waits(&stream, "t1", "approval", "a1");
        synchronized(&stream);
        frame(
            &stream,
            "t1:input_resolved:q1",
            "input_resolved",
            "t1",
            json!({"requestId": "q1"}),
        );
        assert_eq!(next(&mut seen).await.event_id, "t1:input_resolved:q1");
        frame(
            &stream,
            "t1:input_resolved:a1",
            "input_resolved",
            "t1",
            json!({"requestId": "a1"}),
        );
        assert_eq!(next(&mut seen).await.event_id, "t1:input_resolved:a1");
        assert!(seen.try_recv().is_err());
        task.abort();
    }

    /// Conn evicted the MCP session (HTTP 404) after a wait it answered: a new MCP session
    /// asks again. A 404 on a session just opened is a refusal.
    #[tokio::test]
    async fn an_evicted_mcp_session_is_opened_again() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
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
        assert_eq!(settled_run(&next(&mut seen).await), "r1");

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

    /// The typed reason passes through with its run; an older Conn Server sends none, and a newer one's word is unknown.
    #[tokio::test]
    async fn turn_failure_roundtrip_relays_the_typed_reason() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
        let stream = next(&mut conn.streams).await;
        synchronized(&stream);
        for (n, reason, want) in [
            (
                1,
                json!("rate_limited"),
                Some(TurnFailureReason::RateLimited),
            ),
            (2, json!("a_later_reason"), Some(TurnFailureReason::Unknown)),
            (3, json!(null), None),
        ] {
            let run = format!("run:t1:{n}");
            let mut data =
                json!({"runId": run, "errorClass": "usage_limit", "errorCode": "api_error_429"});
            if !reason.is_null() {
                data["errorReason"] = reason;
            }
            frame(
                &stream,
                &format!("t1:turn_failed:{run}"),
                "turn_failed",
                "t1",
                data,
            );
            let Event::TurnFailed {
                run_id,
                error_code,
                error_reason,
                ..
            } = next(&mut seen).await.event
            else {
                panic!("expected a failure")
            };
            assert_eq!((run_id, error_reason), (run, want));
            assert_eq!(error_code.as_deref(), Some("api_error_429"));
        }
        task.abort();
    }

    /// With every wait slot taken, a turn end waits for a free slot: never dropped.
    #[tokio::test]
    async fn a_turn_end_past_the_wait_limit_waits_for_a_slot() {
        let mut conn = fake_conn::start().await;
        let (task, mut seen, _relay) = relay(&conn, 1);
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
        assert_eq!(settled_run(&next(&mut seen).await), "r1");
        let second = next(&mut conn.waits).await;
        assert_eq!(second.arguments["threadId"], "t2");
        second.reply.send(settled("x1")).unwrap();
        let settle = next(&mut seen).await;
        assert_eq!(
            (settle.thread_id.as_str(), settled_run(&settle)),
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
        let (task, mut seen, _relay) = relay(&conn, MAX_WAITS);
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
        assert_eq!(settled_run(&settle), "run:t1:2");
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

    /// A guest that holds one receipt file, `<handoff>.json`.
    struct OneReceipt(&'static str);

    impl Instances for OneReceipt {
        async fn sync_home_files(
            &self,
            _: u64,
            _: Vec<orbit_proto::instance::AgentHomeFile>,
            _: std::time::Instant,
        ) -> Result<(), String> {
            unreachable!("no turn is sent")
        }

        async fn session(&self, _: u64, _: Access) -> Result<Session, String> {
            unreachable!("reading a receipt opens no Conn session")
        }

        async fn receipt(&self, instance: u64, handoff: &str) -> ReceiptFile {
            assert_eq!(instance, 7);
            if handoff == self.0 {
                ReceiptFile::Present("{}".into())
            } else {
                ReceiptFile::Missing
            }
        }
    }

    /// A receipt call reads the one file its handoff ID names, in the UUID's canonical form.
    #[tokio::test]
    async fn a_receipt_call_reads_the_file_its_handoff_id_names() {
        const HANDOFF: &str = "019b2000-0009-7000-8000-000000000001";
        let relay = Relay::new(OneReceipt(HANDOFF), "/srv/workspace").unwrap();
        let read = |handoff: &str| {
            relay.task_receipt(TaskReceipt {
                instance_id: 7,
                handoff: uuid::Uuid::parse_str(handoff).unwrap(),
            })
        };
        assert_eq!(read(HANDOFF).await, Ok(ReceiptFile::Present("{}".into())));
        assert_eq!(
            read(&HANDOFF.to_uppercase().replace('-', "")).await,
            Ok(ReceiptFile::Present("{}".into()))
        );
        assert_eq!(
            read("00000000-0000-4000-8000-000000000001").await,
            Ok(ReceiptFile::Missing)
        );
    }

    /// A guest whose observe session reaches the Conn at `origin`.
    struct Observing(String);

    impl Instances for Observing {
        async fn sync_home_files(
            &self,
            _: u64,
            _: Vec<orbit_proto::instance::AgentHomeFile>,
            _: std::time::Instant,
        ) -> Result<(), String> {
            unreachable!("no turn is sent")
        }

        async fn session(&self, _: u64, access: Access) -> Result<Session, String> {
            assert!(matches!(access, Access::Observe));
            Ok(Session::new(
                self.0.clone(),
                zeroize::Zeroizing::new("observe-1".into()),
            ))
        }

        async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
            unreachable!("reading metrics reads no receipt")
        }
    }

    /// A Conn that answers both metric routes and, when `mcp` is on, the read-only thread tools.
    async fn metrics_conn(mcp: bool, work_settled: bool, progress: Option<&'static str>) -> String {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse as _, routing::get};
        use serde_json::{Value, json};

        let usage = || async {
            Json(json!({
                "threadId": "t1",
                "totals": {"inputTokens": 1, "cachedInputTokens": 0, "cacheCreationTokens": 0,
                           "outputTokens": 0, "reasoningTokens": 0, "otherInputTokens": 0,
                           "otherOutputTokens": 0, "turns": 0},
                "models": [], "turnsWithoutUsage": 1, "costUsd": null, "costSource": "unreported"
            }))
        };
        let diff = || async {
            Json(json!({"threadId": "t1", "turns": 0, "files": 0, "additions": 0, "deletions": 0}))
        };
        let tools = move |Json(request): Json<Value>| async move {
            if !mcp {
                return StatusCode::NOT_FOUND.into_response();
            }
            let content = match (
                request["method"].as_str(),
                request["params"]["name"].as_str(),
            ) {
                (Some("initialize"), _) => {
                    return axum::response::Response::builder()
                        .header("mcp-session-id", "metrics-mcp")
                        .body(axum::body::Body::empty())
                        .unwrap();
                }
                (Some("notifications/initialized"), _) => {
                    return StatusCode::ACCEPTED.into_response();
                }
                (_, Some("conn_thread_read")) => {
                    assert_eq!(request["params"]["arguments"]["limit"], 1);
                    let mut read = json!({"thread": {"threadId": "t1", "status": "running",
                        "activeRunId": "run:t1:1", "latestRunId": "run:t1:1", "runCount": 1, "itemCount": 193,
                        "updatedAt": "2026-12-17T22:57:00.000Z", "pendingBackgroundTasks": []},
                        "items": []});
                    if let Some(at) = progress {
                        read["thread"]["lastWorkProgressAt"] = json!(at);
                    }
                    read
                }
                (_, Some("conn_thread_wait")) => {
                    let arguments = &request["params"]["arguments"];
                    assert_eq!(arguments["untilDelegatedWorkSettled"], true);
                    assert_eq!(arguments["timeoutMs"], 1);
                    json!({"threadId": "t1", "runId": "run:t1:1", "status": "running",
                           "timedOut": !work_settled})
                }
                other => panic!("unexpected MCP call {other:?}"),
            };
            Json(json!({"jsonrpc": "2.0", "id": 1,
                        "result": {"isError": false, "structuredContent": content}}))
            .into_response()
        };
        let router = Router::new()
            .route("/api/orbit/threads/t1/usage", get(usage))
            .route("/api/orbit/threads/t1/line-diff", get(diff))
            // Conn answers about the run the path names; `run:t1:9` stands for a mixed-up answer.
            .route(
                "/api/orbit/threads/t1/runs/{run}",
                get(
                    |axum::extract::Path(run): axum::extract::Path<String>| async move {
                        match run.as_str() {
                            "run:t1:1" | "run:t1:9" => Json(json!({
                                "threadId": "t1", "runId": "run:t1:1", "status": "failed", "completedAt": null,
                                "errorClass": "transport_error", "errorCode": "connection_lost",
                                "errorReason": "transport_lost",
                                "work": {"firstRunId": "run:t1:1", "lastRunId": "run:t1:3", "status": "running"}
                            }))
                            .into_response(),
                            _ => StatusCode::NOT_FOUND.into_response(),
                        }
                    },
                ),
            )
            .route(
                "/mcp",
                axum::routing::post(tools).delete(|| async { StatusCode::NO_CONTENT }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        origin
    }

    /// A metrics call also reads the thread's live activity: its items inside a run that is still
    /// going, and whether Conn still holds its delegated work.
    #[tokio::test]
    async fn a_metrics_call_reads_the_threads_live_activity() {
        let call = || TaskMetrics {
            instance_id: 7,
            thread_id: "t1".into(),
            run_id: Some("run:t1:1".into()),
            base_commit: None,
        };
        let progress = Some("2026-12-17T22:58:00.123Z");
        let relay = Relay::new(
            Observing(metrics_conn(true, false, progress).await),
            "/srv/workspace",
        )
        .unwrap();
        let reply = relay.task_metrics(call()).await.unwrap();
        assert_eq!(reply.usage.unwrap().turns_without_usage, 1);
        assert_eq!(reply.line_diff.unwrap().files, 0);
        let activity = reply.activity.unwrap();
        assert_eq!(activity.item_count, 193);
        assert_eq!(activity.run_count, 1);
        assert_eq!(activity.active_run_id.as_deref(), Some("run:t1:1"));
        assert_eq!(activity.status.as_deref(), Some("running"));
        assert_eq!(
            activity.updated_at.as_deref(),
            Some("2026-12-17T22:57:00.000Z")
        );
        assert_eq!(activity.last_work_progress_at.as_deref(), progress);
        assert_eq!(activity.work_settled, Some(false));
        assert!(activity.busy());

        let relay = Relay::new(
            Observing(metrics_conn(true, true, None).await),
            "/srv/workspace",
        )
        .unwrap();
        let activity = relay.task_metrics(call()).await.unwrap().activity.unwrap();
        assert_eq!(activity.last_work_progress_at, None);
        assert_eq!(activity.work_settled, Some(true));

        // `turn_failure_roundtrip`: the state is of exactly the run that was asked about. A run Conn does not know, an
        // older Conn Server's missing route and an answer about another run are no state.
        assert_eq!(activity.latest_run_id.as_deref(), Some("run:t1:1"));
        let run = activity.run.unwrap();
        assert_eq!(
            (run.run_id.as_str(), run.status.as_str()),
            ("run:t1:1", "failed")
        );
        assert_eq!(run.error_reason, Some(TurnFailureReason::TransportLost));
        // Another run goes on with its work: the Hub must hear that, or it takes the run for over.
        let work = run.work.unwrap();
        assert_eq!(
            (work.last_run_id.as_str(), work.status.as_str()),
            ("run:t1:3", "running")
        );
        for other in [None, Some("run:t1:2"), Some("run:t1:9")] {
            let mut asked = call();
            asked.run_id = other.map(str::to_owned);
            let activity = relay.task_metrics(asked).await.unwrap().activity.unwrap();
            assert_eq!(activity.run, None, "{other:?}");
        }
        let mut invalid = call();
        invalid.run_id = Some("../usage".into());
        assert!(relay.task_metrics(invalid).await.is_err());

        // A Conn without the tools still answers the metrics, without activity.
        let relay = Relay::new(
            Observing(metrics_conn(false, true, None).await),
            "/srv/workspace",
        )
        .unwrap();
        let reply = relay.task_metrics(call()).await.unwrap();
        assert!(reply.usage.is_ok());
        assert!(reply.activity.is_none());
    }

    /// The base commit reaches Conn Server's line diff as `?base=`, and only there. A call without one
    /// asks as before, and a base that is no commit ID never leaves the agent.
    #[tokio::test]
    async fn a_metrics_call_forwards_its_base_commit_to_the_line_diff() {
        use axum::{Json, Router, extract::RawQuery, routing::get};
        use serde_json::json;

        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = asked.clone();
        let router = Router::new().route(
            "/api/orbit/threads/t1/{kind}",
            get(
                move |axum::extract::Path(kind): axum::extract::Path<String>,
                      RawQuery(query): RawQuery| async move {
                    seen.lock().unwrap().push((kind, query));
                    Json(
                        json!({"threadId": "t1", "turns": 0, "files": 2, "additions": 3,
                        "deletions": 1}),
                    )
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let relay = Relay::new(Observing(origin), "/srv/workspace").unwrap();
        let call = |base: Option<&str>| TaskMetrics {
            instance_id: 7,
            thread_id: "t1".into(),
            run_id: None,
            base_commit: base.map(str::to_owned),
        };

        let base = "0123456789abcdef0123456789abcdef01234567";
        for (base, query) in [(None, None), (Some(base), Some(format!("base={base}")))] {
            let reply = relay.task_metrics(call(base)).await.unwrap();
            assert_eq!(reply.line_diff.unwrap().additions, 3);
            let mut routes = std::mem::take(&mut *asked.lock().unwrap());
            routes.sort();
            assert_eq!(
                routes,
                [("line-diff".to_owned(), query), ("usage".to_owned(), None)]
            );
        }
        for invalid in [
            "",
            "main",
            "--output=/tmp/x",
            "0123456",
            &format!("{base}&x=1"),
        ] {
            let error = relay.task_metrics(call(Some(invalid))).await.unwrap_err();
            assert!(error.starts_with("conn.invalid_base: "), "{error}");
        }
        assert!(asked.lock().unwrap().is_empty());
    }

    /// A Conn Server whose `GET /api/orbit/work` answers `status` with `body`, checking the
    /// observe token.
    async fn work_conn_server(status: u16, body: serde_json::Value) -> String {
        use axum::{Json, Router, http::HeaderMap, http::StatusCode, routing::get};

        let router = Router::new().route(
            "/api/orbit/work",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer observe-1");
                (StatusCode::from_u16(status).unwrap(), Json(body))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        origin
    }

    fn work_row(path: &str, work: serde_json::Value, reason: Option<&str>) -> serde_json::Value {
        json!({"path": path, "projectId": "p1", "threadIds": ["t1"], "work": work, "reason": reason})
    }

    fn checkout_work(
        state: &str,
        unpushed: u64,
        paths: &[&str],
        truncated: bool,
    ) -> serde_json::Value {
        json!({
            "state": state, "branch": "task-1", "headCommit": "abc123", "hasRemote": true,
            "hasUpstream": true, "aheadOfUpstream": unpushed, "behindUpstream": 0, "stashes": 0,
            "unpushed": {"count": unpushed, "head": unpushed, "truncated": false,
                "branches": if unpushed > 0 { json!([{"name": "task-1", "count": unpushed}]) } else { json!([]) },
                "commits": if unpushed > 0 { json!([{"sha": "abc123", "subject": "wip"}]) } else { json!([]) }},
            "uncommitted": {"files": paths.len(), "insertions": 0, "deletions": 0,
                "paths": paths, "truncated": truncated}
        })
    }

    fn snapshot(state: &str, rows: Vec<serde_json::Value>, truncated: bool) -> serde_json::Value {
        json!({"readAt": "2026-12-18T10:00:00.000Z", "state": state, "checkouts": rows,
               "truncated": truncated})
    }

    async fn task_work_from(status: u16, body: serde_json::Value) -> Result<Work, String> {
        let relay = Relay::new(
            Observing(work_conn_server(status, body).await),
            "/srv/workspace",
        )
        .unwrap();
        relay.task_work(TaskWork { instance_id: 7 }).await
    }

    /// A clean checkout passes on as Conn Server's clean row.
    #[tokio::test]
    async fn task_work_passes_on_a_clean_checkout() {
        let work = task_work_from(
            200,
            snapshot(
                "clean",
                vec![work_row(
                    "/srv/workspace",
                    checkout_work("clean", 0, &[], false),
                    None,
                )],
                false,
            ),
        )
        .await
        .unwrap();
        assert_eq!(work.state, conn::WorkSummary::Clean);
        assert!(!work.truncated);
        let [row] = work.checkouts.as_slice() else {
            panic!("one row: {work:?}")
        };
        assert_eq!(row.path, "/srv/workspace");
        assert_eq!(row.project_id.as_deref(), Some("p1"));
        assert_eq!(row.thread_ids, ["t1"]);
        assert_eq!(row.reason, None);
        let checkout = row.work.as_ref().unwrap();
        assert_eq!(checkout.state, conn::CheckoutState::Clean);
        assert_eq!(checkout.unpushed.count, 0);
        assert_eq!(checkout.uncommitted.files, 0);
    }

    /// Dirty, untracked and unpushed work each keep their details.
    #[tokio::test]
    async fn task_work_keeps_dirty_untracked_and_unpushed_work() {
        let work = task_work_from(
            200,
            snapshot(
                "dirty",
                vec![
                    work_row(
                        "/srv/a",
                        checkout_work("dirty", 0, &["src/lib.rs"], false),
                        None,
                    ),
                    work_row(
                        "/srv/b",
                        checkout_work("dirty", 0, &["untracked.txt"], false),
                        None,
                    ),
                    work_row("/srv/c", checkout_work("dirty", 2, &[], false), None),
                ],
                false,
            ),
        )
        .await
        .unwrap();
        assert_eq!(work.state, conn::WorkSummary::Dirty);
        let rows: Vec<_> = work
            .checkouts
            .iter()
            .map(|row| row.work.as_ref().unwrap())
            .collect();
        assert!(
            rows.iter()
                .all(|work| work.state == conn::CheckoutState::Dirty)
        );
        assert_eq!(rows[0].uncommitted.paths, ["src/lib.rs"]);
        assert_eq!(rows[1].uncommitted.paths, ["untracked.txt"]);
        assert_eq!(rows[2].unpushed.count, 2);
        assert_eq!(rows[2].unpushed.commits[0].sha, "abc123");
        assert_eq!(rows[2].ahead_of_upstream, 2);
    }

    /// Conn Server reports `clean` for a checkout that is not a repository and for an empty list.
    /// Both reach the caller as they are, so it can see that nothing was read.
    #[tokio::test]
    async fn task_work_keeps_a_non_repository_and_an_empty_list_unread() {
        let work = task_work_from(
            200,
            snapshot(
                "clean",
                vec![work_row(
                    "/srv/workspace",
                    json!(null),
                    Some("not_a_repository"),
                )],
                false,
            ),
        )
        .await
        .unwrap();
        assert_eq!(work.state, conn::WorkSummary::Clean);
        assert!(work.checkouts[0].work.is_none());
        assert_eq!(
            work.checkouts[0].reason.as_deref(),
            Some("not_a_repository")
        );

        let work = task_work_from(200, snapshot("clean", vec![], false))
            .await
            .unwrap();
        assert!(work.checkouts.is_empty());
    }

    /// A truncated list and truncated details stay marked, and a failed git read stays unknown.
    #[tokio::test]
    async fn task_work_keeps_truncated_and_git_failed_rows() {
        let work = task_work_from(
            200,
            snapshot(
                "unknown",
                vec![
                    work_row("/srv/a", json!(null), Some("git_failed")),
                    work_row("/srv/b", checkout_work("dirty", 0, &["x"], true), None),
                ],
                true,
            ),
        )
        .await
        .unwrap();
        assert_eq!(work.state, conn::WorkSummary::Unknown);
        assert!(work.truncated);
        assert!(work.checkouts[0].work.is_none());
        assert_eq!(work.checkouts[0].reason.as_deref(), Some("git_failed"));
        assert!(
            work.checkouts[1]
                .work
                .as_ref()
                .unwrap()
                .uncommitted
                .truncated
        );
    }

    /// An unreachable Conn Server, an error status, an unreadable or oversized body and a refused
    /// session are errors, never clean work.
    #[tokio::test]
    async fn task_work_reports_an_unreachable_or_failing_conn_server_as_an_error() {
        // Nothing listens on a port that was just freed.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let relay = Relay::new(Observing(closed), "/srv/workspace").unwrap();
        let error = relay
            .task_work(TaskWork { instance_id: 7 })
            .await
            .unwrap_err();
        assert!(error.starts_with("conn.unavailable:"), "{error}");

        let error = task_work_from(503, json!({"error": "down"}))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            "conn.request_failed: Conn returned HTTP 503 Service Unavailable"
        );

        let error = task_work_from(200, json!({"state": "clean"}))
            .await
            .unwrap_err();
        assert!(error.starts_with("conn.response_invalid:"), "{error}");

        let big = "x".repeat(conn::MAX_WORK_BYTES);
        let error = task_work_from(
            200,
            snapshot(
                "clean",
                vec![work_row(&big, checkout_work("clean", 0, &[], false), None)],
                false,
            ),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("conn.response_invalid:"), "{error}");

        struct Parked;
        impl Instances for Parked {
            async fn sync_home_files(
                &self,
                _: u64,
                _: Vec<orbit_proto::instance::AgentHomeFile>,
                _: std::time::Instant,
            ) -> Result<(), String> {
                unreachable!("no turn is sent")
            }

            async fn session(&self, _: u64, _: Access) -> Result<Session, String> {
                Err("conn.unavailable: the Instance is not running".into())
            }
            async fn receipt(&self, _: u64, _: &str) -> ReceiptFile {
                unreachable!("reading work reads no receipt")
            }
        }
        let relay = Relay::new(Parked, "/srv/workspace").unwrap();
        assert_eq!(
            relay.task_work(TaskWork { instance_id: 7 }).await,
            Err("conn.unavailable: the Instance is not running".into())
        );
    }

    /// Another node stores the ID this node's observation used to carry as `Nats-Msg-Id` first. JetStream still stores
    /// the observation, which carries none.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_forged_message_id_suppresses_no_observation() {
        let nats = crate::test_nats::Nats::start().await;
        let js = jetstream::new(async_nats::connect(&nats.url).await.unwrap());
        let observations = js
            .create_stream(jetstream::stream::Config {
                name: orbit_proto::stream::conn_observations("orbit"),
                subjects: vec![conn::observation_subject("orbit", "*")],
                duplicate_window: Duration::from_secs(15 * 60),
                ..Default::default()
            })
            .await
            .unwrap();
        let observation = Observation {
            instance_id: 7,
            event_id: "event-1".into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: Utc::now(),
            initial: false,
            event: Event::TurnFinished {
                run_id: "run-1".into(),
            },
        };
        let subject = conn::observation_subject("orbit", "node-1");
        let mut forged = async_nats::HeaderMap::new();
        forged.insert("Nats-Msg-Id", format!("{subject}:7:event-1"));
        js.publish_with_headers(
            conn::observation_subject("orbit", "node-2"),
            forged,
            "forged".into(),
        )
        .await
        .unwrap()
        .await
        .unwrap();

        let (_connected, connection) = watch::channel((1, true));
        let publisher = Publisher {
            js,
            subject: subject.clone(),
            connection,
        };
        tokio::time::timeout(Duration::from_secs(10), publisher.store(&observation))
            .await
            .expect("the observation is stored");
        let stored = observations
            .get_last_raw_message_by_subject(&subject)
            .await
            .expect("the observation was suppressed");
        let stored_observation: Observation = serde_json::from_slice(&stored.payload).unwrap();
        assert_eq!(stored_observation.event_id, "event-1");
        assert!(stored.headers.get("Nats-Msg-Id").is_none());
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

    #[tokio::test]
    async fn wait_for_connect_wakes_only_on_connected_transitions() {
        let (tx, mut rx) = watch::channel((0_u64, false));
        set_connected(&tx, true);
        tokio::time::timeout(Duration::from_secs(1), wait_for_connect(&mut rx))
            .await
            .expect("initial connect wakes");
        assert_eq!(*rx.borrow(), (1, true));

        set_connected(&tx, false);
        assert!(
            tokio::time::timeout(Duration::from_millis(20), wait_for_connect(&mut rx))
                .await
                .is_err(),
            "disconnect alone does not wake"
        );

        set_connected(&tx, true);
        tokio::time::timeout(Duration::from_secs(1), wait_for_connect(&mut rx))
            .await
            .expect("reconnect wakes");
        assert_eq!(*rx.borrow(), (3, true));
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
