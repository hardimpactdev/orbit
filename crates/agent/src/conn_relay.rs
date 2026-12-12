//! Follows Conn's sidecar stream and forwards its observations to the Gateway.

mod http;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use async_nats::jetstream;
use chrono::{DateTime, Utc};
use futures::StreamExt as _;
use orbit_proto::conn::{self, Event, Inventory, Observation, ReceiptFile};
use orbit_proto::rpc::{TaskMetrics, TaskMetricsReply, TaskTurn, TaskTurnReply};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::task::JoinSet;

pub use http::Session;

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

    async fn relay_instance(&self, id: u64, publisher: &Publisher) {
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

    async fn stream(&self, session: &Session, sink: &mut Sink<'_, I>) -> (bool, http::EventError) {
        let mut lines = match session.events(&self.http).await {
            Ok(lines) => lines,
            Err(error) => return (false, error),
        };
        let mut data = None;
        let mut snapshot = Some(Vec::new());
        while let Some(Ok(line)) = lines.next().await {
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
                            break;
                        }
                        snapshot.push(observation);
                    } else {
                        sink.emit(observation).await;
                    }
                }
            }
        }
        (snapshot.is_none(), http::EventError::Disconnected)
    }
}

#[derive(Clone)]
struct Publisher {
    js: jetstream::Context,
    subject: String,
    connection: watch::Receiver<(u64, bool)>,
}

impl Publisher {
    async fn publish(&self, observation: &Observation) {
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
}

struct Sink<'a, I> {
    id: u64,
    instances: &'a I,
    publisher: &'a Publisher,
    state: &'a mut State,
}

impl<I: Instances> Sink<'_, I> {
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
        if self.state.ids.contains(&observation.event_id) {
            return;
        }
        if let Event::TurnFinished { run_id, receipt } = &mut observation.event {
            *receipt = if file_id(run_id) {
                self.instances.receipt(self.id, run_id).await
            } else {
                ReceiptFile::Invalid
            };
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
            WireKind::TurnFinished { run_id } => Event::TurnFinished {
                run_id,
                receipt: ReceiptFile::Missing,
            },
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
            "run:with
newline",
        ] {
            assert!(!file_id(malformed));
        }
    }
}
