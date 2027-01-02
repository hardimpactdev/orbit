//! The Hub owns the Conn relay inventory. Extensions opt in by Instance ID.
//!
//! A node reports what happens in its chats as observations, over JetStream or the message bus. Either way the extensions of
//! the Hub get them, one at a time for each node and Instance. One that they took does not reach them again, whichever way and
//! however late it comes ([`Chats`]).

pub mod catalog;

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    future::Future,
    time::Duration,
};

use async_nats::jetstream::Message;
use futures::{StreamExt as _, stream::FuturesUnordered};
use orbit_extension::{AcceptedTaskTurn, Extension, HostResult, Refusal};
use orbit_proto::{
    ask, conn,
    jetstream::{self, Acknowledge, ConsumerPullStream, PullFailure, Verdict, with_progress_ack},
    rpc::{
        self, TaskHistory, TaskHistoryReply, TaskMetrics, TaskMetricsReply, TaskReceipt, TaskTurn,
        TaskWork,
    },
    stream,
};

use crate::asks::{self, Failure};
use crate::bus::Callee;
use crate::node_requests::NodeRequests;
use crate::{AppState, api, db, extensions};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(50);
const METRICS_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
/// A `task.work` call: the Orbit Agent's own 20 s deadline for the session and Conn Server's read, and a little more.
const WORK_TIMEOUT: Duration = Duration::from_secs(25);
/// A `task.history` call: the Orbit Agent's own 25 s deadline for the session and Conn's pages, and a little more.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);
/// How often JetStream delivers an observation that an extension keeps refusing, before the
/// relay drops it. A refused observation must not hold the consumer's pending window.
const HOOK_DELIVERIES: i64 = 5;

pub async fn start(state: &AppState) -> anyhow::Result<NodeRequests> {
    let requests = NodeRequests::subscribe(
        &state.nats,
        conn::inventory_subject(&state.subject_prefix, "*"),
    )
    .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub async fn serve(mut requests: NodeRequests) {
    requests
        .serve(1, |request| async move {
            let inventory = inventory(&request.node)
                .await
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            request.reply.json(&inventory).await
        })
        .await;
}

/// Answers the nodes over the message bus from now on which Instances' chats they follow.
pub fn answer_inventory(state: &AppState) {
    state.asks.on(ask::CONN_INVENTORY, async |node: String, _| {
        Ok::<_, Failure>(inventory(&node).await?)
    });
}

/// Takes the nodes' observations over the message bus from now on. As over NATS, only once the extensions reconciled their
/// interrupted Operations.
///
/// The answer comes after every extension took the observation, or refused it [`HOOK_DELIVERIES`] times. Until then the node
/// tells it again. A node that waits no longer stops nothing: the observation goes on to the extensions, and its repeat finds
/// what became of it.
pub fn answer_chats(state: &AppState) {
    let app = state.clone();
    state.asks.on(ask::CHAT, move |node: String, payload| {
        let state = app.clone();
        async move {
            let chat: ask::Chat = asks::read(&payload)?;
            if !chat.is_valid() {
                return Err(asks::Refusal::new(asks::INVALID, "the request is malformed").into());
            }
            let chats = std::sync::Arc::clone(&state.chats);
            let taken = chats.to_the_end(node, chat, |node, observation| async move {
                deliver(&node, &observation).await
            });
            if taken.await? {
                Ok(())
            } else {
                Err(Failure::Failed(
                    "an extension refused the observation".into(),
                ))
            }
        }
    });
}

/// How many refused observations the Hub counts at once.
const REFUSED: usize = 1024;

/// The observations the extensions had, whichever way they came. An acknowledgement or an answer can get lost, the Hub can
/// restart before JetStream has it, an agent can start anew, and a node can be on both transports. What the extensions took is
/// in the records for as long as the Instance exists ([`db::conn::observation_taken`]), and is not given to them again.
#[derive(Default)]
pub struct Chats {
    /// How often each observation was refused that came over the bus: node, Instance and
    /// [`conn::Observation::identity`].
    refused: std::sync::Mutex<VecDeque<(LaneKey, String, i64)>>,
    /// One observation of a [`LaneKey`] at a time.
    lanes: std::sync::Mutex<HashMap<LaneKey, std::sync::Weak<tokio::sync::Mutex<()>>>>,
}

impl Chats {
    async fn lane(&self, key: LaneKey) -> tokio::sync::OwnedMutexGuard<()> {
        let lane = {
            let mut lanes = self.lanes.lock().expect("conn lanes lock poisoned");
            lanes.retain(|_, lane| lane.strong_count() > 0);
            let known = lanes.get(&key).and_then(std::sync::Weak::upgrade);
            known.unwrap_or_else(|| {
                let lane = std::sync::Arc::default();
                lanes.insert(key, std::sync::Arc::downgrade(&lane));
                lane
            })
        };
        lane.lock_owned().await
    }

    /// Has `deliver` give the observation to the extensions, unless they took it before. Answers whether they did, then or
    /// now. One they did not take can come again.
    async fn once(
        &self,
        node: &str,
        observation: &conn::Observation,
        deliver: impl Future<Output = anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let identity = observation.identity();
        self.known_as(&identity, node, observation, deliver).await
    }

    /// [`Self::once`] for the observation that the records know as `identity`.
    async fn known_as(
        &self,
        identity: &str,
        node: &str,
        observation: &conn::Observation,
        deliver: impl Future<Output = anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let failed = |error: laravel::Error| anyhow::anyhow!("{error}");
        let instance = observation.instance_id;
        let _lane = self.lane((node.to_owned(), instance)).await;
        if matches!(observation.event, conn::Event::Current { .. }) {
            // No event, but what is true now: it counts each time it is told.
            return deliver.await;
        }
        let taken = db::conn::observation_taken(node, instance, identity).await;
        if taken.map_err(failed)? {
            return Ok(true);
        }
        let taken = deliver.await?;
        if taken && let Err(error) = db::conn::take_observation(node, instance, identity).await {
            // They have it all the same, so it is no reason to have it sent again.
            tracing::warn!(%error, instance, event = %observation.event_id, "cannot note a Conn observation as taken");
        }
        Ok(taken)
    }

    /// [`Self::once`] for one that comes over the bus, where nothing else counts how often it was refused. One that was
    /// refused too often is dropped there, as JetStream's are ([`settle`]).
    async fn over_bus(
        &self,
        node: &str,
        chat: &ask::Chat,
        deliver: impl Future<Output = anyhow::Result<bool>>,
    ) -> anyhow::Result<bool> {
        let observation = &chat.observation;
        let lane = (node.to_owned(), observation.instance_id);
        let event = chat.identity();
        if self.refusals(&lane, &event) >= HOOK_DELIVERIES {
            return Ok(true);
        }
        let taken = self.known_as(&event, node, observation, deliver).await;
        let taken = taken.unwrap_or_else(|error| {
            let (instance, event) = (observation.instance_id, &observation.event_id);
            tracing::warn!(%error, instance, %event, "Conn observation delivery failed");
            false
        });
        let refusals = self.count(lane.clone(), event.clone(), taken);
        let done = settle(taken, refusals) == Settle::Acknowledge;
        if done && matches!(observation.event, conn::Event::Current { .. }) {
            // It is true all the same, so the next time it is told it counts again.
            self.count(lane, event, true);
        }
        Ok(done)
    }

    /// [`Self::over_bus`], also when the caller gives up: the bus drops the future of a call that the node cancels.
    async fn to_the_end<D, F>(
        self: std::sync::Arc<Self>,
        node: String,
        chat: ask::Chat,
        deliver: D,
    ) -> anyhow::Result<bool>
    where
        D: FnOnce(String, conn::Observation) -> F,
        F: Future<Output = anyhow::Result<bool>> + Send + 'static,
    {
        let deliver = deliver(node.clone(), chat.observation.clone());
        let told = async move { self.over_bus(&node, &chat, deliver).await };
        laravel::task::spawn(told).await?
    }

    fn refusals(&self, lane: &LaneKey, event: &str) -> i64 {
        let refused = self.refused.lock().expect("conn refusals lock poisoned");
        let known = refused.iter().find(|one| one.0 == *lane && one.1 == event);
        known.map_or(0, |(_, _, refusals)| *refusals)
    }

    /// Counts another refusal, unless it was `taken`. Answers how many there are by now.
    fn count(&self, lane: LaneKey, event: String, taken: bool) -> i64 {
        let refusals = self.refusals(&lane, &event) + 1;
        let mut refused = self.refused.lock().expect("conn refusals lock poisoned");
        refused.retain(|one| one.0 != lane || one.1 != event);
        if taken {
            return 0;
        }
        if refused.len() == REFUSED {
            refused.pop_front();
        }
        refused.push_back((lane, event, refusals));
        refusals
    }
}

async fn inventory(node: &str) -> db::Result<conn::Inventory> {
    let mut desired = HashSet::new();
    for slug in db::extensions::enabled().await? {
        if let Some(extension) = extensions::registry().find(&slug) {
            desired.extend(extension.conn_instances().await.map_err(|error| {
                laravel::Error::msg(format!(
                    "could not read Conn relay Instances: {}",
                    error.code
                ))
            })?);
        }
    }
    if desired.is_empty() {
        return Ok(conn::Inventory {
            instances: Vec::new(),
        });
    }

    let rows = db::sql("SELECT i.id FROM instances i
                        JOIN conn_environments e ON e.instance_id = i.id AND e.node = i.node
                        WHERE i.node = (SELECT id FROM nodes WHERE name = ?1) AND i.status = 'active' AND i.power = 'awake' ORDER BY i.id")?
        .bind(node)
        .select()
        .await?;
    let mut instances = Vec::new();
    for row in rows {
        let id = row.try_get::<i64>(0)?;
        if desired.contains(&id) {
            instances
                .push(u64::try_from(id).map_err(|_| laravel::Error::msg("invalid Instance ID"))?);
        }
    }
    Ok(conn::Inventory { instances })
}

/// The refusal of a delivery whose environment no reachable node serves.
const NODE_UNAVAILABLE: &str = "conn.node_unavailable";

/// Who serves a Conn environment.
enum Serving {
    /// Its node and, unless the node's own Conn Server does, the Instance.
    By(Callee, Option<u64>),
    /// The Hub knows the environment, but its node takes no calls yet.
    Unavailable,
    /// The Hub has no record of it: its Instance or node was removed, or never had one.
    Missing,
}

/// Who serves the Conn environment `environment`. Its record lasts as long as its Instance or node does, whether that is
/// online or not.
async fn serving(state: &AppState, environment: &str) -> db::Result<Serving> {
    let Some(node) = db::conn::serving_node(environment).await? else {
        return Ok(Serving::Missing);
    };
    let Some(callee) = Callee::find(state, &node).await? else {
        return Ok(Serving::Unavailable);
    };
    let instance = db::conn::by_environment(environment)
        .await?
        .map(|env| u64::try_from(env.instance_id))
        .transpose()
        .map_err(|_| laravel::Error::msg("invalid Instance ID"))?;
    Ok(Serving::By(callee, instance))
}

/// Route by the owner environment, independently of the capture's destination.
pub(crate) async fn annotation_deliver(
    state: &AppState,
    call: &mut rpc::AnnotationDeliver,
) -> db::Result<Result<rpc::AnnotationDeliverReply, String>> {
    let Serving::By(callee, instance) = serving(state, &call.environment_id).await? else {
        return Ok(Err(NODE_UNAVAILABLE.into()));
    };
    call.instance_id = instance;
    let retry = crate::operations::call_retry_window(state, &callee.node).await?;
    Ok(callee.call(state, call, PROMPT_TIMEOUT, retry).await)
}

/// Routes a task event as [`annotation_deliver`] routes an annotation. A call the Agent did not answer, or does not know
/// yet, can be sent again, and so can one for an environment that is only away. One the Hub has no record of never answers.
/// Only a call's code is kept: an error's free text can hold private information.
pub(crate) async fn task_deliver(
    state: &AppState,
    event: orbit_proto::conn::TaskDelivery,
) -> db::Result<rpc::TaskDeliverReply> {
    let retryable = |code: &str| rpc::TaskDeliverReply::Retryable {
        code: code.to_owned(),
        message: String::new(),
    };
    let (callee, instance_id) = match serving(state, &event.environment_id).await? {
        Serving::By(callee, instance) => (callee, instance),
        Serving::Unavailable => return Ok(retryable(NODE_UNAVAILABLE)),
        Serving::Missing => {
            return Ok(rpc::TaskDeliverReply::Permanent {
                code: rpc::ENVIRONMENT_MISSING.to_owned(),
                message: String::new(),
            });
        }
    };
    let retry = crate::operations::call_retry_window(state, &callee.node).await?;
    let call = rpc::TaskDeliver { instance_id, event };
    let answer = callee.call(state, &call, PROMPT_TIMEOUT, retry).await;
    Ok(answer.unwrap_or_else(|error| {
        let code = error.split(':').next().unwrap_or_default();
        retryable(match code {
            "rpc.unsupported" | "rpc.unknown" => code,
            _ => "delivery_error",
        })
    }))
}

/// Owner threads live on registered hosts only. Never route a configuration to an instance.
pub(crate) async fn task_owner_thread(
    state: &AppState,
    mut call: rpc::TaskOwnerThread,
) -> db::Result<rpc::TaskOwnerThreadReply> {
    let retryable = |code: &str| rpc::TaskOwnerThreadReply::Retryable {
        code: code.to_owned(),
        message: String::new(),
    };
    let Some(env) = db::conn::node_env_by_environment(&call.environment_id).await? else {
        return Ok(rpc::TaskOwnerThreadReply::Permanent {
            code: rpc::ENVIRONMENT_MISSING.to_owned(),
            message: String::new(),
        });
    };
    let Some(callee) = Callee::find(state, &env.node).await? else {
        return Ok(retryable(NODE_UNAVAILABLE));
    };
    call.instance_id = None;
    let retry = crate::operations::call_retry_window(state, &callee.node).await?;
    Ok(callee
        .call(state, &call, PROMPT_TIMEOUT, retry)
        .await
        .unwrap_or_else(|error| {
            let code = error.split(':').next().unwrap_or_default();
            retryable(match code {
                "rpc.unsupported" | "rpc.unknown" => code,
                _ => "delivery_error",
            })
        }))
}

fn review_support(answer: Result<rpc::Answer<bool>, rpc::CallError>) -> HostResult<()> {
    match answer {
        Ok(rpc::Answer::Ok(true)) => return Ok(()),
        Ok(rpc::Answer::Ok(false)) => {}
        Ok(rpc::Answer::Error(message)) if message.starts_with("rpc.unknown:") => {}
        _ => {
            return Err(Refusal::new(
                502,
                "conn.prompt_failed",
                "Could not confirm read-only review support.",
            ));
        }
    }
    Err(Refusal::new(
        502,
        rpc::REVIEW_UNAVAILABLE,
        "Update orbit-agent to support read-only task review, then retry with task:start.",
    ))
}

pub async fn turn(state: &AppState, call: &TaskTurn) -> HostResult<AcceptedTaskTurn> {
    let target = target(state, call.instance_id).await?;
    let callee = &target.callee;
    if let Some(provider) = started_provider(&call.target) {
        require_approved_clis(state, &callee.node, provider).await?;
    }
    let retry = crate::operations::call_retry_window(state, &callee.node)
        .await
        .map_err(api::ApiError::from)?;
    if matches!(call.target, rpc::TaskTurnTarget::Review { .. }) {
        let ready = rpc::TaskReviewReady {};
        review_support(callee.answer(state, &ready, PROMPT_TIMEOUT, retry).await)?;
    }
    let reply = callee
        .call(state, call, PROMPT_TIMEOUT, retry)
        .await
        .map_err(|message| {
            task_refusal(&message)
                .unwrap_or_else(|| Refusal::new(502, "conn.prompt_failed", message))
        })?;
    Ok(AcceptedTaskTurn {
        environment_id: target.environment_id,
        thread_id: reply.thread_id,
        run_id: reply.run_id,
    })
}

/// The Conn provider instance a turn starts or switches its thread to. A running thread keeps the CLI it has.
fn started_provider(target: &rpc::TaskTurnTarget) -> Option<&str> {
    match target {
        rpc::TaskTurnTarget::Review { target, .. } => started_provider(target),
        rpc::TaskTurnTarget::New { model, .. } | rpc::TaskTurnTarget::Configure { model, .. } => {
            Some(model.instance_id.as_str())
        }
        rpc::TaskTurnTarget::Existing { .. } => None,
    }
}

/// Refuses a turn that starts an agent on a Linux node that does not hold the approved release of
/// the turn's provider CLI yet. Such a node missed a rollout: its Agent compares only with the set
/// it holds, and would start the withdrawn CLI. Unrelated CLIs that did not change do not block the
/// turn, and a canary currently upgrading from the proven fleet set (`provider_approval.first`) may
/// keep starting agents on the proven fleet release until its converge finishes. A custom provider
/// instance whose driver only Conn Server knows requires the full approved set. The Agent then
/// checks that the release is active on disk. A VM on a Mac runs its template's CLIs, which a task
/// start checks.
async fn require_approved_clis(state: &AppState, node: &str, provider: &str) -> HostResult<()> {
    let Some(record) = db::get_node(node).await.map_err(api::ApiError::from)? else {
        return Ok(());
    };
    if record.platform != "linux" {
        return Ok(());
    }
    let approval = db::provider_approval::load()
        .await
        .map_err(api::ApiError::from)?;
    // Before the Hub knows its baseline no order carries a set, so there is none to hold.
    let Some(approved) = approval.of(&record) else {
        return Ok(());
    };
    // The state bucket keeps the last report of a node that was away. Only a node that never reported has none, and its
    // Agent then decides alone.
    let Some(report) = state.node_states.latest(node) else {
        return Ok(());
    };
    let cli = orbit_proto::provider_cli::cli_for_driver(provider);
    let canary_for_node = approval
        .first
        .as_ref()
        .is_some_and(|first| first.node == node);
    let current = report.provider_clis.as_ref().is_some_and(|clis| {
        clis.holds_approved(&approved, cli)
            || (canary_for_node
                && approval
                    .fleet_of(&record)
                    .is_some_and(|fleet| clis.holds_approved(&fleet, cli)))
    });
    if current {
        return Ok(());
    }
    let detail = match cli {
        Some(cli) => {
            format!("conn.provider_cli_missing: {node} does not hold the approved {cli} CLI yet")
        }
        None => format!(
            "conn.provider_cli_missing: {node} does not hold the approved provider CLIs yet"
        ),
    };
    Err(Refusal::new(502, "conn.prompt_failed", detail))
}

/// The longest Conn Server refusal text relayed, in UTF-8 bytes, counted before the code is added.
const MAX_TASK_REFUSAL: usize = 512;

/// Preserve model, effort and review capability refusals only with short, safe text.
fn task_refusal(message: &str) -> Option<Refusal> {
    [
        rpc::TASK_MODEL_REFUSED,
        rpc::TASK_EFFORT_REFUSED,
        rpc::REVIEW_UNAVAILABLE,
    ]
    .into_iter()
    .find_map(|code| {
        let text = message.strip_prefix(code)?.strip_prefix(": ")?;
        safe_refusal(text).then(|| Refusal::new(502, code, text))
    })
}

/// Whether `text` is one nonblank line of printable characters of at most [`MAX_TASK_REFUSAL`]
/// UTF-8 bytes.
fn safe_refusal(text: &str) -> bool {
    text.len() <= MAX_TASK_REFUSAL
        && !text.trim().is_empty()
        && !text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
}

pub async fn metrics(
    state: &AppState,
    environment_id: &str,
    call: &TaskMetrics,
) -> HostResult<TaskMetricsReply> {
    let target = target(state, call.instance_id).await?;
    if target.environment_id != environment_id {
        return Err(unavailable());
    }
    let retry = crate::operations::call_retry_window(state, &target.callee.node)
        .await
        .map_err(api::ApiError::from)?;
    target
        .callee
        .call(state, call, METRICS_TIMEOUT, retry)
        .await
        .map_err(|message| Refusal::new(502, "conn.metrics_failed", message))
}

/// Reads one bounded page of a task thread's history on the node of an awake restricted Instance, in the environment
/// the caller recorded. The node checks and bounds the page; a node or Conn that does not answer is a refusal, never an
/// empty history.
pub async fn history(
    state: &AppState,
    environment_id: &str,
    call: &TaskHistory,
) -> HostResult<TaskHistoryReply> {
    let target = target(state, call.instance_id).await?;
    if target.environment_id != environment_id {
        return Err(unavailable());
    }
    target
        .callee
        .call(state, call, HISTORY_TIMEOUT, Duration::ZERO)
        .await
        .map_err(|message| Refusal::new(502, "conn.history_failed", message))
}

/// Reads one receipt on the node of an active restricted Instance. A node that does not answer is a refusal, never a
/// missing receipt.
pub async fn receipt(state: &AppState, call: &TaskReceipt) -> HostResult<conn::ReceiptFile> {
    let target = target(state, call.instance_id).await?;
    target
        .callee
        .call(state, call, RECEIPT_TIMEOUT, Duration::ZERO)
        .await
        .map_err(|message| Refusal::new(502, "conn.receipt_failed", message))
}

/// Reads Conn Server's unsaved-work snapshot of an awake restricted Instance from its node. The Orbit Agent finds the
/// Instance's Conn session itself, so only the node and its seal key are needed here; an Instance without a Conn
/// session answers an error, never clean work.
pub async fn work(state: &AppState, call: &TaskWork) -> HostResult<conn::Work> {
    let id = i64::try_from(call.instance_id).map_err(|_| unavailable())?;
    let instance = db::instances::get(id)
        .await
        .map_err(api::ApiError::from)?
        .filter(|instance| {
            !instance.is_production()
                && instance.status == db::instances::status::ACTIVE
                && instance.power == db::instances::power::AWAKE
        })
        .ok_or_else(unavailable)?;
    if !db::instances::restricted_guest(id)
        .await
        .map_err(api::ApiError::from)?
    {
        return Err(unavailable());
    }
    callee(state, &instance.node)
        .await?
        .call(state, call, WORK_TIMEOUT, Duration::ZERO)
        .await
        .map_err(|message| Refusal::new(502, "conn.work_failed", message))
}

/// `node` for a call, or the refusal that nothing reaches it.
async fn callee(state: &AppState, node: &str) -> HostResult<Callee> {
    Callee::find(state, node)
        .await
        .map_err(api::ApiError::from)?
        .ok_or_else(|| Refusal::new(503, "conn.node_unavailable", "The node has no seal key."))
}

struct Target {
    callee: Callee,
    environment_node: String,
    environment_id: String,
}

/// Check the same local records as a turn, without contacting the agent.
pub(crate) async fn task_environment(state: &AppState, id: i64) -> HostResult<Option<String>> {
    let target = target(state, u64::try_from(id).map_err(|_| unavailable())?).await?;
    Ok((state.presence.is_online(&target.callee.node)
        && target.environment_node == target.callee.node
        && !target.environment_id.trim().is_empty())
    .then_some(target.environment_id))
}

/// The same records for the Instances of `ids` in one query, where `consumer` may also use the environment: it is
/// the serving node or holds a direct grant to it.
pub(crate) async fn task_environments(
    state: &AppState,
    ids: &[i64],
    consumer: &str,
) -> db::Result<std::collections::HashMap<i64, String>> {
    let rows = db::sql(
        "SELECT i.id, (SELECT name FROM nodes WHERE id = i.node), c.environment_id
         FROM instances i
         JOIN instance_restricted_guests g ON g.instance_id = i.id
         JOIN conn_environments c ON c.instance_id = i.id AND c.node = i.node
         JOIN nodes n ON n.id = i.node AND n.seal_key IS NOT NULL
         WHERE i.id IN (SELECT value FROM json_each(?1)) AND i.kind <> ?3 AND i.status = ?4 AND i.power = ?5
           AND trim(coalesce(c.environment_id, '')) <> ''
           AND (i.node = (SELECT id FROM nodes WHERE name = ?2) OR EXISTS (
               SELECT 1 FROM node_access a WHERE a.consumer = (SELECT id FROM nodes WHERE name = ?2) AND a.serving = i.node))",
    )?
    .bind(db::json_list(ids)?)
    .bind(consumer)
    .bind(db::instances::kind::PRODUCTION)
    .bind(db::instances::status::ACTIVE)
    .bind(db::instances::power::AWAKE)
    .select()
    .await?;
    let mut environments = std::collections::HashMap::new();
    for row in rows {
        if state.presence.is_online(&row.try_get::<String>(1)?) {
            environments.insert(row.try_get(0)?, row.try_get(2)?);
        }
    }
    Ok(environments)
}

async fn target(state: &AppState, instance_id: u64) -> HostResult<Target> {
    let id = i64::try_from(instance_id).map_err(|_| unavailable())?;
    let instance = db::instances::get(id)
        .await
        .map_err(api::ApiError::from)?
        .filter(|instance| {
            !instance.is_production()
                && instance.status == db::instances::status::ACTIVE
                && instance.power == db::instances::power::AWAKE
        })
        .ok_or_else(unavailable)?;
    if !db::instances::restricted_guest(id)
        .await
        .map_err(api::ApiError::from)?
    {
        return Err(unavailable());
    }
    let environment = db::conn::get(id)
        .await
        .map_err(api::ApiError::from)?
        .ok_or_else(unavailable)?;
    let environment_id = environment.environment_id.ok_or_else(unavailable)?;
    Ok(Target {
        callee: callee(state, &instance.node).await?,
        environment_node: environment.node,
        environment_id,
    })
}

fn unavailable() -> Refusal {
    Refusal::conflict(
        "conn.instance_unavailable",
        "Conn needs an active restricted Instance.",
    )
}

/// The Conn observations consumer's resilient durable pull stream.
pub type ObservationMessages = ConsumerPullStream;

/// Makes or keeps the Hub's durable Conn observations consumer and opens its pull stream.
///
/// # Errors
///
/// Returns the JetStream error when the stream, consumer or initial pull cannot be opened.
pub async fn start_observations(state: &AppState) -> anyhow::Result<ObservationMessages> {
    open_observations(&state.nats, &state.subject_prefix).await
}

async fn open_observations(
    nats: &async_nats::Client,
    prefix: &str,
) -> anyhow::Result<ObservationMessages> {
    use async_nats::jetstream::{
        consumer::{self, AckPolicy, DeliverPolicy},
        context::ConsumerInfoErrorKind,
    };

    let stream = async_nats::jetstream::new(nats.clone())
        .get_stream(stream::conn_observations(prefix))
        .await
        .map_err(|error| anyhow::anyhow!("Conn observations stream: {error}"))?;
    // A consumer that exists keeps the place it started from: the server refuses to change it.
    let deliver_policy = match stream.consumer_info(stream::HUB_CONN).await {
        Ok(info) => info.config.deliver_policy,
        Err(error) if error.kind() == ConsumerInfoErrorKind::NotFound => DeliverPolicy::All,
        Err(error) => anyhow::bail!("Conn observations consumer: {error}"),
    };
    let consumer = stream
        .create_consumer(consumer::pull::Config {
            durable_name: Some(stream::HUB_CONN.into()),
            deliver_policy,
            ack_policy: AckPolicy::Explicit,
            ack_wait: OBSERVATION_ACK_WAIT,
            max_ack_pending: 256,
            ..Default::default()
        })
        .await
        .map_err(|error| anyhow::anyhow!("Conn observations consumer: {error}"))?;
    ConsumerPullStream::open_consumer(consumer)
        .await
        .map_err(|error| anyhow::anyhow!("Conn observations pull: {error}"))
}

/// Relays Conn observations to the extensions until the consumer ends.
///
/// # Errors
///
/// Returns why the consumer could not open or ended.
pub async fn observations(state: &AppState) -> anyhow::Result<()> {
    serve_observations(state.clone(), start_observations(state).await?).await
}

/// Relays the observations [`start_observations`] opened until the pull stream ends fatally.
/// Transient pull errors are recovered inside [`ObservationMessages`]; a failed observation is
/// settled on its own and never ends the relay.
///
/// # Errors
///
/// Always returns why the pull stream ended.
pub async fn serve_observations(
    state: AppState,
    observations: ObservationMessages,
) -> anyhow::Result<()> {
    relay_observations(observations, |token, observation| {
        let chats = std::sync::Arc::clone(&state.chats);
        async move {
            let node = crate::db::node_wire::named(&token).await;
            let Some(node) = node.map_err(|error| anyhow::anyhow!("{error}"))? else {
                tracing::warn!(node = %token, "a Conn observation of nobody the Hub knows by this token dropped");
                return Ok(true);
            };
            let node = node.name;
            let deliver = deliver(&node, &observation);
            chats.once(&node, &observation, deliver).await
        }
    })
    .await
}

/// Whether the relay is done with everything the agent that is `token` on NATS observed. What waits here is only worth
/// something as long as the token is the node's.
///
/// # Errors
/// NATS did not say.
pub(crate) async fn drained(state: &AppState, token: &str) -> anyhow::Result<bool> {
    use async_nats::jetstream::{context::GetStreamErrorKind, stream::LastRawMessageErrorKind};

    let stream = async_nats::jetstream::new(state.nats.clone())
        .get_stream(stream::conn_observations(&state.subject_prefix))
        .await;
    let stream = match stream {
        Ok(stream) => stream,
        Err(error)
            if matches!(error.kind(), GetStreamErrorKind::JetStream(e)
                if e.error_code() == async_nats::jetstream::ErrorCode::STREAM_NOT_FOUND) =>
        {
            return Ok(true);
        }
        Err(error) => anyhow::bail!("Conn observations stream: {error}"),
    };
    let subject = conn::observation_subject(&state.subject_prefix, token);
    let last = match stream.get_last_raw_message_by_subject(&subject).await {
        Ok(last) => last.sequence,
        Err(error) if error.kind() == LastRawMessageErrorKind::NoMessageFound => return Ok(true),
        Err(error) => anyhow::bail!("the last Conn observation of {token}: {error}"),
    };
    let relay = stream
        .consumer_info(stream::HUB_CONN)
        .await
        .map_err(|error| anyhow::anyhow!("Conn observations consumer: {error}"))?;
    Ok(relay.ack_floor.stream_sequence >= last)
}

async fn relay_observations<D, F>(messages: ObservationMessages, deliver: D) -> anyhow::Result<()>
where
    D: Fn(String, conn::Observation) -> F,
    F: Future<Output = anyhow::Result<bool>>,
{
    relay_with(messages, HELD_TIMEOUT, |_| PullFailure::Fatal, deliver).await?;
    anyhow::bail!("Conn observation subscription ended")
}

/// How long JetStream waits for an observation's acknowledgement. Delivery sends progress acknowledgements, so a long
/// extension hook (a task store lock) does not use it up.
const OBSERVATION_ACK_WAIT: Duration = Duration::from_secs(120);
/// When JetStream sends a refused or failed observation again. Later observations of its Instance wait for it.
const REDELIVER_AFTER: Duration = Duration::from_secs(15);
/// Longest time a lane waits for a held sequence to be redelivered before releasing the hold.
/// Covers both normal NAK redelivery and a lost NAK falling back to [`OBSERVATION_ACK_WAIT`], while
/// guaranteeing a sequence evicted from the limits-retained stream cannot deadlock the lane.
const HELD_TIMEOUT: Duration = Duration::from_secs(135);

/// What the relay reads from one JetStream delivery.
trait Delivery: Acknowledge + Send + Sync + 'static {
    fn subject(&self) -> &str;
    fn payload(&self) -> &[u8];
    /// The stream sequence and how often JetStream delivered the message.
    fn position(&self) -> anyhow::Result<(u64, i64)>;
}

impl Delivery for Message {
    fn subject(&self) -> &str {
        self.message.subject.as_str()
    }

    fn payload(&self) -> &[u8] {
        &self.message.payload
    }

    fn position(&self) -> anyhow::Result<(u64, i64)> {
        let info = self.info().map_err(|error| anyhow::anyhow!("{error}"))?;
        Ok((info.stream_sequence, info.delivered))
    }
}

/// A held stream sequence waiting for redelivery, bounded by `until` so an evicted sequence cannot
/// deadlock its Instance's lane forever.
#[derive(Debug, Clone, Copy)]
struct Held {
    sequence: u64,
    until: tokio::time::Instant,
}

/// Whose observations a [`Lane`] holds: the node that published them, by its token in the subject NATS lets only that node publish
/// on, and the Instance they name. A node may name any Instance, so another node's observations never hold up, or stand
/// in for, those of the node the Instance is on.
type LaneKey = (String, u64);

/// One Instance's observations from one node, in stream order.
struct Lane<M> {
    /// An observation of this Instance is being delivered.
    applying: bool,
    /// The sequence of an observation that waits for redelivery. Later observations wait behind it.
    held: Option<Held>,
    queue: VecDeque<PendingObservation<M>>,
}

impl<M> Default for Lane<M> {
    fn default() -> Self {
        Self {
            applying: false,
            held: None,
            queue: VecDeque::new(),
        }
    }
}

impl<M> Lane<M> {
    fn idle(&self) -> bool {
        !self.applying && self.held.is_none() && self.queue.is_empty()
    }
}

struct PendingObservation<M> {
    node: String,
    sequence: u64,
    deliveries: i64,
    message: M,
    observation: conn::Observation,
}

impl<M> PendingObservation<M> {
    fn lane(&self) -> LaneKey {
        (self.node.clone(), self.observation.instance_id)
    }
}

fn next_hold_deadline<M>(lanes: &HashMap<LaneKey, Lane<M>>) -> Option<tokio::time::Instant> {
    lanes
        .values()
        .filter_map(|lane| lane.held.map(|held| held.until))
        .min()
}

/// Reads `messages` until the stream ends or returns a fatal pull error. Each [`LaneKey`]'s
/// observations are delivered one at a time in stream order; an observation that must come back
/// holds back later observations of its lane up to `held_timeout` so an evicted sequence can
/// never deadlock the lane.
async fn relay_with<M, E, C, D, F>(
    mut messages: impl futures::Stream<Item = Result<M, E>> + Unpin,
    held_timeout: Duration,
    classify: C,
    deliver: D,
) -> anyhow::Result<()>
where
    M: Delivery,
    E: std::fmt::Display,
    C: Fn(&E) -> PullFailure,
    D: Fn(String, conn::Observation) -> F,
    F: Future<Output = anyhow::Result<bool>>,
{
    let mut applying = FuturesUnordered::new();
    let mut lanes = HashMap::<LaneKey, Lane<M>>::new();
    let mut started = HashSet::new();
    let apply = |pending| apply_observation(pending, &deliver);
    loop {
        let next_expiry = next_hold_deadline(&lanes);
        tokio::select! {
            Some((key, sequence, outcome)) = applying.next() => {
                started.remove(&sequence);
                let Entry::Occupied(mut lane) = lanes.entry(key) else { continue };
                let lane_state = lane.get_mut();
                lane_state.applying = false;
                if outcome == Settle::Redeliver {
                    lane_state.held = Some(Held {
                        sequence,
                        until: tokio::time::Instant::now() + held_timeout,
                    });
                } else if let Some(next) = lane_state.queue.pop_front() {
                    lane_state.applying = true;
                    started.insert(next.sequence);
                    applying.push(apply(next));
                }
                if lane.get().idle() {
                    lane.remove();
                }
            }
            () = async {
                match next_expiry {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            } => {
                let now = tokio::time::Instant::now();
                let expired: Vec<LaneKey> = lanes
                    .iter()
                    .filter_map(|(key, lane)| {
                        lane.held
                            .filter(|held| held.until <= now)
                            .map(|_| key.clone())
                    })
                    .collect();
                for key in expired {
                    let (node, instance) = key.clone();
                    let Entry::Occupied(mut lane) = lanes.entry(key) else { continue };
                    let lane_state = lane.get_mut();
                    if let Some(held) = lane_state.held.take() {
                        tracing::warn!(
                            %node,
                            instance,
                            sequence = held.sequence,
                            "held Conn observation missed redelivery window; releasing lane"
                        );
                    }
                    if !lane_state.applying
                        && let Some(next) = lane_state.queue.pop_front()
                    {
                        lane_state.applying = true;
                        started.insert(next.sequence);
                        applying.push(apply(next));
                    }
                    if lane.get().idle() {
                        lane.remove();
                    }
                }
            }
            message = messages.next() => {
                let Some(message) = message else { return Ok(()) };
                let message = match message {
                    Ok(message) => message,
                    Err(error) => {
                        if classify(&error) == PullFailure::Fatal {
                            anyhow::bail!("Conn observation pull failed: {error}");
                        }
                        tracing::warn!(%error, "Conn observation pull failed");
                        continue;
                    }
                };
                let Some(pending) = pending_observation(message).await else {
                    continue;
                };
                // JetStream may redeliver an observation that is still being delivered.
                if started.contains(&pending.sequence) {
                    continue;
                }
                let lane = lanes.entry(pending.lane()).or_default();
                if lane.held.is_some_and(|held| held.sequence == pending.sequence) {
                    lane.held = None;
                } else if let Some(queued) = lane.queue.iter_mut().find(|queued| queued.sequence == pending.sequence) {
                    // Keep the newest delivery, whose acknowledgement JetStream expects.
                    *queued = pending;
                    continue;
                } else if lane.applying || lane.held.is_some() || !lane.queue.is_empty() {
                    lane.queue.push_back(pending);
                    continue;
                }
                lane.applying = true;
                started.insert(pending.sequence);
                applying.push(apply(pending));
            }
        }
    }
}

/// Reads one delivery. A message that can never be delivered is terminated, so JetStream does not send it again.
async fn pending_observation<M: Delivery>(message: M) -> Option<PendingObservation<M>> {
    let observation = match serde_json::from_slice::<conn::Observation>(message.payload()) {
        Ok(observation) => observation,
        Err(error) => {
            tracing::warn!(%error, "invalid Conn observation terminated");
            settle_logged(&message, Verdict::Term).await;
            return None;
        }
    };
    let Some(node) = message.subject().split('.').nth(2).map(str::to_owned) else {
        tracing::warn!("Conn observation on a subject without a node terminated");
        settle_logged(&message, Verdict::Term).await;
        return None;
    };
    match message.position() {
        Ok((sequence, deliveries)) => Some(PendingObservation {
            node,
            sequence,
            deliveries,
            message,
            observation,
        }),
        Err(error) => {
            tracing::warn!(%error, "Conn observation without JetStream metadata terminated");
            settle_logged(&message, Verdict::Term).await;
            None
        }
    }
}

/// Delivers one observation to the extensions while keeping it alive, and settles it. Answers its lane, its
/// sequence and how it was settled.
async fn apply_observation<M, D, F>(
    pending: PendingObservation<M>,
    deliver: &D,
) -> (LaneKey, u64, Settle)
where
    M: Delivery,
    D: Fn(String, conn::Observation) -> F,
    F: Future<Output = anyhow::Result<bool>>,
{
    let key = pending.lane();
    let PendingObservation {
        node,
        sequence,
        deliveries,
        message,
        observation,
    } = pending;
    let instance = observation.instance_id;
    let event = observation.event_id.clone();
    let delivered =
        with_progress_ack(&message, OBSERVATION_ACK_WAIT, deliver(node, observation)).await;
    let taken = delivered.unwrap_or_else(|error| {
        tracing::warn!(%error, instance, %event, "Conn observation delivery failed");
        false
    });
    let settled = settle(taken, deliveries);
    let verdict = match settled {
        Settle::Acknowledge => Verdict::Ack,
        Settle::Redeliver => Verdict::Nak(REDELIVER_AFTER),
    };
    settle_logged(&message, verdict).await;
    (key, sequence, settled)
}

/// What the relay does with an observation after the extensions saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settle {
    Acknowledge,
    Redeliver,
}

/// An observation every extension took is acknowledged. A refused or failed one is delivered again, up to
/// [`HOOK_DELIVERIES`] times, and is then dropped.
fn settle(taken: bool, deliveries: i64) -> Settle {
    if taken || deliveries >= HOOK_DELIVERIES {
        Settle::Acknowledge
    } else {
        Settle::Redeliver
    }
}

/// Answers a delivery. A lost answer is logged: JetStream sends the message again after its acknowledgement wait.
async fn settle_logged(message: &impl Acknowledge, verdict: Verdict) {
    if let Err(error) = jetstream::settle(message, verdict).await {
        tracing::warn!(%error, ?verdict, "Conn observation acknowledgement failed");
    }
}

/// Hands an observation from `node` to the enabled extensions. An extension's refusal is logged
/// and is not an error here.
pub async fn observed(node: &str, observation: &conn::Observation) -> anyhow::Result<()> {
    deliver(node, observation).await.map(drop)
}

/// [`observed`], with whether every enabled extension took the observation.
async fn deliver(node: &str, observation: &conn::Observation) -> anyhow::Result<bool> {
    let Ok(instance) = i64::try_from(observation.instance_id) else {
        return Ok(true);
    };
    let Some(instance) = db::instances::get(instance)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
    else {
        return Ok(true);
    };
    if instance.node != node {
        return Ok(true);
    }
    let enabled = db::extensions::enabled()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let registry = extensions::registry();
    Ok(notify(
        enabled.iter().filter_map(|slug| registry.find(slug)),
        observation,
    )
    .await)
}

/// Gives the observation to each extension. One extension's refusal stays its own: it is logged,
/// the other extensions still get the observation, and the relay goes on. Returns whether every
/// extension took it.
async fn notify<'a>(
    extensions: impl Iterator<Item = &'a dyn Extension>,
    observation: &conn::Observation,
) -> bool {
    let mut taken = true;
    for extension in extensions {
        if let Err(refusal) = extension.observe_conn(observation).await {
            tracing::warn!(
                extension = extension.slug(),
                code = refusal.code,
                instance = observation.instance_id,
                event = %observation.event_id,
                "extension refused a Conn observation"
            );
            taken = false;
        }
    }
    taken
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use futures::future::BoxFuture;
    use orbit_proto::jetstream::testing::{Recorder, Sent};

    use super::*;

    #[test]
    fn task_review_boundary_only_explicit_incompatibility_refuses_selection() {
        use rpc::{Answer, CallError};
        review_support(Ok(Answer::Ok(true))).unwrap();
        for answer in [
            Answer::Ok(false),
            Answer::Error("rpc.unknown: no call task.review.ready".into()),
        ] {
            assert_eq!(
                review_support(Ok(answer)).unwrap_err().code,
                rpc::REVIEW_UNAVAILABLE
            );
        }
        for answer in [
            Err(CallError::NoResponders),
            Err(CallError::TimedOut),
            Err(CallError::Failed("rpc.unknown: synthetic-secret".into())),
            Ok(Answer::Error("agent.busy: synthetic-secret".into())),
        ] {
            let error = review_support(answer).unwrap_err();
            assert_eq!(error.code, "conn.prompt_failed");
            assert!(!error.message.contains("synthetic-secret"));
        }
    }

    /// The relay serves the restricted Instance of every owner alike: to its own node and to a node with a grant to it, never
    /// to another node. An unrestricted Instance is never served.
    #[laravel::test(app = crate::testing::testing)]
    async fn the_relay_serves_restricted_instances_of_every_owner_behind_the_grant(
        app: laravel::Application,
    ) {
        use db::instances::{self as idb, RestrictedGuestOwner};

        let state = crate::testing::state(&app).await;
        let now = chrono::Utc::now();
        for (node, host) in [("host", "10.44.0.5"), ("laptop", "10.44.0.6")] {
            db::insert_node(node, host, &[], now).await.unwrap();
        }
        db::record_seal_key("host", "synthetic-seal-key")
            .await
            .unwrap();
        crate::presence::test_seen("host", "0.1.0", now)
            .await
            .unwrap();
        let mut ids = Vec::new();
        for (slug, owner) in [
            ("task", Some(RestrictedGuestOwner::Task)),
            ("run", Some(RestrictedGuestOwner::ScheduleRun)),
            ("caller", Some(RestrictedGuestOwner::Caller)),
            ("plain", None),
        ] {
            let slug = format!("{slug}-shop");
            let id = crate::testing::instance_on("host", &slug, "laravel-app", idb::status::ACTIVE)
                .await;
            if let Some(owner) = owner {
                idb::restrict_guest(id, owner).await.unwrap();
            }
            db::conn::reserve(id, "host", "10.44.0.5", (3800, 3999), now)
                .await
                .unwrap()
                .unwrap();
            db::conn::set_environment_id(id, &format!("env-{id}"), now)
                .await
                .unwrap();
            ids.push(id);
        }
        let (plain, restricted) = ids.split_last().unwrap();
        let every: HashMap<i64, String> = restricted
            .iter()
            .map(|id| (*id, format!("env-{id}")))
            .collect();
        let served =
            async |consumer: &str| task_environments(&state, &ids, consumer).await.unwrap();
        assert_eq!(served("host").await, every);
        assert_eq!(served("laptop").await, HashMap::new(), "without a grant");
        db::access::add_grant("laptop", "host", now).await.unwrap();
        assert_eq!(served("laptop").await, every, "with a grant");

        for id in restricted {
            let environment = task_environment(&state, *id).await.unwrap();
            assert_eq!(environment, Some(format!("env-{id}")));
        }
        let refused = task_environment(&state, *plain).await.unwrap_err();
        assert_eq!(refused.code, "conn.instance_unavailable");
    }

    struct Hook {
        slug: &'static str,
        refuses: bool,
        seen: AtomicUsize,
    }

    impl Hook {
        fn new(slug: &'static str, refuses: bool) -> Self {
            Self {
                slug,
                refuses,
                seen: AtomicUsize::new(0),
            }
        }
    }

    impl Extension for Hook {
        fn slug(&self) -> &'static str {
            self.slug
        }

        fn description(&self) -> &'static str {
            "A Conn observer."
        }

        fn observe_conn<'a>(
            &'a self,
            _observation: &'a conn::Observation,
        ) -> BoxFuture<'a, HostResult<()>> {
            self.seen.fetch_add(1, Ordering::SeqCst);
            let refused = self
                .refuses
                .then(|| Refusal::new(500, "tasks.database", "The task store is unavailable."));
            Box::pin(async move { refused.map_or(Ok(()), Err) })
        }
    }

    /// A delivery as the relay reads it, recording its acknowledgements.
    struct Fake {
        subject: String,
        payload: Vec<u8>,
        sequence: u64,
        deliveries: i64,
        acks: Recorder,
    }

    impl Acknowledge for Fake {
        async fn acknowledge(
            &self,
            kind: async_nats::jetstream::AckKind,
        ) -> Result<(), async_nats::Error> {
            self.acks.acknowledge(kind).await
        }

        async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
            self.acks.acknowledge_confirmed().await
        }
    }

    impl Delivery for Fake {
        fn subject(&self) -> &str {
            &self.subject
        }

        fn payload(&self) -> &[u8] {
            &self.payload
        }

        fn position(&self) -> anyhow::Result<(u64, i64)> {
            Ok((self.sequence, self.deliveries))
        }
    }

    fn observation(instance_id: u64, event_id: &str) -> conn::Observation {
        conn::Observation {
            instance_id,
            event_id: event_id.into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: chrono::Utc::now(),
            initial: false,
            event: conn::Event::TurnFailed {
                run_id: "run".into(),
                error_class: None,
                error_code: None,
                error_reason: None,
            },
        }
    }

    /// The `deliveries`th delivery of stream message `sequence`, and the acknowledgements sent for it.
    fn delivery(sequence: u64, deliveries: i64, payload: Vec<u8>) -> (Fake, Recorder) {
        delivery_from("node-1", sequence, deliveries, payload)
    }

    fn delivery_from(
        node: &str,
        sequence: u64,
        deliveries: i64,
        payload: Vec<u8>,
    ) -> (Fake, Recorder) {
        let acks = Recorder::default();
        let fake = Fake {
            subject: conn::observation_subject("orbit", node),
            payload,
            sequence,
            deliveries,
            acks: acks.clone(),
        };
        (fake, acks)
    }

    fn observed(sequence: u64, deliveries: i64, instance: u64, event: &str) -> (Fake, Recorder) {
        delivery(
            sequence,
            deliveries,
            serde_json::to_vec(&observation(instance, event)).unwrap(),
        )
    }

    type Sender = futures::channel::mpsc::UnboundedSender<Result<Fake, String>>;
    type RelayHandle = (
        Sender,
        Arc<Mutex<Vec<String>>>,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    );

    /// Runs the relay on a channel of deliveries. `deliver` answers each delivery in turn and records the events it saw.
    fn relay_with(
        answers: impl Fn(&str, usize) -> anyhow::Result<bool> + Send + Sync + 'static,
    ) -> RelayHandle {
        relay_with_timeout(HELD_TIMEOUT, answers)
    }

    fn relay_with_timeout(
        held_timeout: Duration,
        answers: impl Fn(&str, usize) -> anyhow::Result<bool> + Send + Sync + 'static,
    ) -> RelayHandle {
        let (send, receive) = futures::channel::mpsc::unbounded();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let answers = Arc::new(answers);
        let log = Arc::clone(&seen);
        let relay = tokio::spawn(super::relay_with(
            receive,
            held_timeout,
            |err: &String| jetstream::classify_status_text(err),
            move |_, observation| {
                let log = Arc::clone(&log);
                let answers = Arc::clone(&answers);
                async move {
                    let attempt = {
                        let mut log = log.lock().unwrap();
                        log.push(observation.event_id.clone());
                        log.iter()
                            .filter(|event| **event == observation.event_id)
                            .count()
                    };
                    answers(&observation.event_id, attempt)
                }
            },
        ));
        (send, seen, relay)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting until {what}");
    }

    /// An observation an extension refuses comes back after a delay. Until it does, the later observation of the same
    /// Instance waits, so the extensions see one Instance's observations in stream order. Another Instance goes on.
    #[tokio::test]
    async fn a_refused_observation_holds_back_later_observations_of_its_instance() {
        let (send, seen, relay) = relay_with(|event, attempt| Ok(!(event == "s1" && attempt == 1)));
        let (first, first_acks) = observed(1, 1, 7, "s1");
        let (second, second_acks) = observed(2, 1, 7, "s2");
        let (other, other_acks) = observed(3, 1, 8, "other");
        for delivery in [first, second, other] {
            send.unbounded_send(Ok(delivery)).unwrap();
        }
        until("the refused observation is sent back", || {
            first_acks.sent() == [Sent::Nak(Some(REDELIVER_AFTER))]
        })
        .await;
        until("the other Instance is delivered", || {
            other_acks.sent() == [Sent::Ack]
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(second_acks.sent().is_empty(), "s2 overtook s1");
        assert!(!seen.lock().unwrap().contains(&"s2".to_owned()));

        let (again, again_acks) = observed(1, 2, 7, "s1");
        send.unbounded_send(Ok(again)).unwrap();
        until("s2 follows s1", || second_acks.sent() == [Sent::Ack]).await;
        assert_eq!(again_acks.sent(), [Sent::Ack]);
        let order: Vec<_> = seen
            .lock()
            .unwrap()
            .iter()
            .filter(|event| *event != "other")
            .cloned()
            .collect();
        assert_eq!(order, ["s1", "s1", "s2"]);

        drop(send);
        tokio::time::timeout(Duration::from_secs(1), relay)
            .await
            .expect("the relay ends with its subscription")
            .unwrap()
            .unwrap();
    }

    /// Two nodes that name the same Instance have a lane each: one node's refused observation holds back its own later
    /// one, never the other node's.
    #[tokio::test]
    async fn two_nodes_naming_one_instance_have_a_lane_each() {
        let (send, seen, relay) = relay_with(|event, _| Ok(event != "refused"));
        let from = |node, sequence, event: &str| {
            let payload = serde_json::to_vec(&observation(7, event)).unwrap();
            delivery_from(node, sequence, 1, payload)
        };
        let (refused, refused_acks) = from("node-2", 1, "refused");
        let (held, held_acks) = from("node-2", 2, "held");
        let (real, real_acks) = from("node-1", 3, "real");
        send.unbounded_send(Ok(refused)).unwrap();
        until("node-2's observation is refused", || {
            refused_acks.sent() == [Sent::Nak(Some(REDELIVER_AFTER))]
        })
        .await;
        send.unbounded_send(Ok(held)).unwrap();
        send.unbounded_send(Ok(real)).unwrap();
        until("node-1's observation is delivered", || {
            real_acks.sent() == [Sent::Ack]
        })
        .await;
        assert!(held_acks.sent().is_empty());
        assert_eq!(*seen.lock().unwrap(), ["refused", "real"]);
        relay.abort();
    }

    /// A database or NATS failure while delivering one observation sends it back later; it never ends the relay. A
    /// failed pull or an unreadable payload does not either: the payload is terminated so it never comes back.
    #[tokio::test]
    async fn transient_failures_and_corrupt_payloads_do_not_end_the_relay() {
        let (send, seen, relay) = relay_with(|event, attempt| {
            if event == "flaky" && attempt == 1 {
                anyhow::bail!("database is locked")
            }
            Ok(true)
        });
        let (flaky, flaky_acks) = observed(1, 1, 7, "flaky");
        let (corrupt, corrupt_acks) = delivery(2, 1, b"{not json".to_vec());
        send.unbounded_send(Ok(flaky)).unwrap();
        send.unbounded_send(Err("missed idle heartbeat".into()))
            .unwrap();
        send.unbounded_send(Ok(corrupt)).unwrap();
        until("the failed observation is sent back", || {
            flaky_acks.sent() == [Sent::Nak(Some(REDELIVER_AFTER))]
        })
        .await;
        until("the corrupt payload is terminated", || {
            corrupt_acks.sent() == [Sent::Term]
        })
        .await;
        assert!(!relay.is_finished());

        let (again, again_acks) = observed(1, 2, 7, "flaky");
        let (next, next_acks) = observed(3, 1, 7, "next");
        send.unbounded_send(Ok(again)).unwrap();
        send.unbounded_send(Ok(next)).unwrap();
        until("both are delivered", || {
            again_acks.sent() == [Sent::Ack] && next_acks.sent() == [Sent::Ack]
        })
        .await;
        assert_eq!(*seen.lock().unwrap(), ["flaky", "flaky", "next"]);
        drop(send);
        tokio::time::timeout(Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// An observation that is refused on its last delivery is acknowledged and dropped, and frees its Instance.
    #[tokio::test]
    async fn the_last_refused_delivery_is_dropped_and_frees_the_instance() {
        let (send, _seen, relay) = relay_with(|event, _| Ok(event != "stuck"));
        let (stuck, stuck_acks) = observed(1, HOOK_DELIVERIES, 7, "stuck");
        let (next, next_acks) = observed(2, 1, 7, "next");
        send.unbounded_send(Ok(stuck)).unwrap();
        send.unbounded_send(Ok(next)).unwrap();
        until("both settle", || {
            stuck_acks.sent() == [Sent::Ack] && next_acks.sent() == [Sent::Ack]
        })
        .await;
        drop(send);
        tokio::time::timeout(Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// If a held sequence is evicted from the stream and never redelivered, the lane releases the
    /// hold once the hold timeout expires so later observations for that Instance are delivered.
    #[tokio::test]
    async fn an_evicted_held_sequence_recovers_after_timeout() {
        let (send, seen, relay) =
            relay_with_timeout(Duration::from_millis(60), |event, _| Ok(event != "evicted"));
        let (first, first_acks) = observed(1, 1, 7, "evicted");
        let (second, second_acks) = observed(2, 1, 7, "after-eviction");
        send.unbounded_send(Ok(first)).unwrap();
        send.unbounded_send(Ok(second)).unwrap();
        until("the refused observation is sent back", || {
            first_acks.sent() == [Sent::Nak(Some(REDELIVER_AFTER))]
        })
        .await;
        // Sequence 1 is never redelivered (simulating eviction from the Limits stream).
        until(
            "the queued observation is released after hold timeout",
            || second_acks.sent() == [Sent::Ack],
        )
        .await;
        assert_eq!(*seen.lock().unwrap(), ["evicted", "after-eviction"]);
        drop(send);
        tokio::time::timeout(Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// A refusing hook used to end the consumer, and with it the Hub. Now it costs one
    /// redelivery: the relay returns, the next extension still sees the observation and the next
    /// observation is delivered as usual.
    #[tokio::test]
    async fn a_refusing_extension_hook_does_not_end_the_relay() {
        let observation = conn::Observation {
            instance_id: 7,
            event_id: "event-1".into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: chrono::Utc::now(),
            initial: false,
            event: conn::Event::TurnFailed {
                run_id: "run".into(),
                error_class: None,
                error_code: None,
                error_reason: None,
            },
        };
        let (refusing, healthy) = (Hook::new("refusing", true), Hook::new("healthy", false));
        let hooks = || [&refusing as &dyn Extension, &healthy].into_iter();

        assert!(!notify(hooks(), &observation).await);
        assert!(!notify(hooks(), &observation).await);
        assert_eq!(refusing.seen.load(Ordering::SeqCst), 2);
        assert_eq!(healthy.seen.load(Ordering::SeqCst), 2);
        assert!(notify([&healthy as &dyn Extension].into_iter(), &observation).await);

        // The refused observation comes back, and leaves the consumer after the last delivery.
        assert_eq!(settle(false, 1), Settle::Redeliver);
        assert_eq!(settle(false, HOOK_DELIVERIES - 1), Settle::Redeliver);
        assert_eq!(settle(false, HOOK_DELIVERIES), Settle::Acknowledge);
        assert_eq!(settle(true, 1), Settle::Acknowledge);
    }

    /// `observation` as the Hub reads it after a node told it over the bus.
    fn as_told(observation: &conn::Observation) -> ask::Chat {
        let told = ask::Chat::of(observation, orbit_redact::plain_word);
        let read = asks::read::<ask::Chat>(&serde_json::to_vec(&told).unwrap()).unwrap();
        assert_eq!(read, told);
        read
    }

    /// Extensions that `answer`, and how often they were asked.
    async fn extension(calls: &AtomicUsize, answer: anyhow::Result<bool>) -> anyhow::Result<bool> {
        calls.fetch_add(1, Ordering::SeqCst);
        tokio::task::yield_now().await;
        answer
    }

    /// Two Instances on `n1`, by their IDs.
    async fn instances() -> [u64; 2] {
        let first = crate::testing::instance("first").await.unsigned_abs();
        let second = crate::testing::instance("second").await.unsigned_abs();
        [first, second]
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_observation_that_was_taken_reaches_no_extension_again() {
        let [id, other] = instances().await;
        let chats = std::cell::RefCell::new(Arc::new(Chats::default()));
        let calls = AtomicUsize::new(0);
        let told = || calls.swap(0, Ordering::SeqCst);
        let tell = async |node: &str, observation: &conn::Observation, bus: bool| {
            let chats = Arc::clone(&chats.borrow());
            let deliver = extension(&calls, Ok(true));
            let taken = if bus {
                chats.over_bus(node, &as_told(observation), deliver).await
            } else {
                chats.once(node, observation, deliver).await
            };
            assert!(taken.unwrap(), "it is acknowledged either way");
        };
        let orders = [
            ("nats, bus, nats", [false, true, false]),
            ("bus, nats, bus", [true, false, true]),
            ("nats", [false; 3]),
            ("bus", [true; 3]),
        ];
        for (event, ways) in orders {
            let one = observation(id, event);
            for bus in ways {
                tell("n1", &one, bus).await;
            }
            assert_eq!(told(), 1, "{event}");
        }
        // Another node, Instance or event is another one.
        let one = observation(id, "nats");
        tell("n2", &one, false).await;
        tell("n1", &observation(other, "nats"), true).await;
        let resolved = conn::Observation {
            event: conn::Event::Cleared {
                request_id: "r1".into(),
            },
            ..one.clone()
        };
        tell("n1", &resolved, false).await;
        assert_eq!(told(), 3);

        // Many others later, and to a Hub that restarted. The agent started anew too, and tells what it finds.
        for n in 0..1100 {
            tell("n1", &observation(id, &n.to_string()), n % 2 == 0).await;
        }
        assert_eq!(told(), 1100);
        *chats.borrow_mut() = Arc::default();
        for (event, _) in orders {
            for bus in [false, true] {
                let again = conn::Observation {
                    initial: true,
                    occurred_at: chrono::Utc::now() + chrono::TimeDelta::minutes(5),
                    ..observation(id, event)
                };
                tell("n1", &again, bus).await;
            }
        }
        assert_eq!(told(), 0);

        // A node leaves Conn Server's own words out over the bus.
        for (event, status) in [
            (
                conn::Event::WaitRefused {
                    run_id: "r1".into(),
                    message: "synthetic words".into(),
                },
                conn::Event::WaitRefused {
                    run_id: "r1".into(),
                    message: conn::WAIT_REFUSED.into(),
                },
            ),
            (
                conn::Event::TurnFailed {
                    run_id: "r1".into(),
                    error_class: Some("provider_error".into()),
                    error_code: Some("synthetic words".into()),
                    error_reason: None,
                },
                conn::Event::TurnFailed {
                    run_id: "r1".into(),
                    error_class: Some("provider_error".into()),
                    error_code: None,
                    error_reason: None,
                },
            ),
        ] {
            for (thread, ways) in [("nats", [false, true, false]), ("bus", [true, false, true])] {
                let one = conn::Observation {
                    event: event.clone(),
                    thread_id: thread.into(),
                    ..observation(id, "words")
                };
                assert_eq!(as_told(&one).observation.event, status);
                for bus in ways {
                    tell("n1", &one, bus).await;
                }
                assert_eq!(told(), 1, "{thread} first");
            }
        }

        // Over both at the same moment.
        let moment = observation(id, "moment");
        tokio::join!(tell("n1", &moment, false), tell("n1", &moment, true));
        assert_eq!(told(), 1);

        // What is known of an Instance goes with it.
        let known = async || {
            let count =
                db::sql("SELECT count(*) FROM conn_observations_taken WHERE instance_id = ?1");
            let count = count.unwrap().bind(other.cast_signed()).scalar::<i64>();
            count.await.unwrap().unwrap()
        };
        assert_eq!(known().await, 1);
        db::instances::delete(other.cast_signed()).await.unwrap();
        assert_eq!(known().await, 0);
    }

    /// The records of a Hub from before the bus carried reports, by the digests that the Hub of `b2df50801` noted for these
    /// events. What it took stays taken: over NATS, and over the bus alone, which leaves Conn Server's own words out.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_observation_an_earlier_hub_took_reaches_no_extension_again() {
        let ids = instances().await;
        let calls = AtomicUsize::new(0);
        let failed = |code: &str| conn::Event::TurnFailed {
            run_id: "r1".into(),
            error_class: Some("provider_error".into()),
            error_code: Some(code.into()),
            error_reason: None,
        };
        let refused = conn::Event::WaitRefused {
            run_id: "r1".into(),
            message: "synthetic words".into(),
        };
        for (name, event, noted) in [
            (
                "refused",
                refused,
                "8e0ee7b4d02f84ed272e38bb3dcd46355ae196323e8d2ad0b1d490301de21946",
            ),
            (
                "failed",
                failed("synthetic words"),
                "4abf3de748b3b736390a2f4c9e018f2fb06f7146b03c4fd70407434d0155b12a",
            ),
            (
                "plain",
                failed("overloaded"),
                "0f06c6b41156a17a60bbfed2f7fd4c705094d64954a1e27c0d8b1728f2f8b2fb",
            ),
        ] {
            // Each Instance hears it in another order, from a Hub that just started with this version.
            for (id, ways) in ids
                .into_iter()
                .zip([[false, false, true], [true, true, false]])
            {
                db::conn::take_observation("n1", id, noted).await.unwrap();
                let chats = Chats::default();
                let whole = conn::Observation {
                    event: event.clone(),
                    ..observation(id, name)
                };
                let bare = as_told(&whole);
                let sent = serde_json::to_string(&bare).unwrap();
                assert!(!sent.contains("synthetic words"), "{sent}");
                for bus in ways {
                    let deliver = extension(&calls, Ok(true));
                    let taken = if bus {
                        chats.over_bus("n1", &bare, deliver).await
                    } else {
                        chats.once("n1", &whole, deliver).await
                    };
                    assert!(taken.unwrap());
                }
                assert_eq!(calls.load(Ordering::SeqCst), 0, "{name}");
            }
        }
        let noted = db::sql("SELECT count(*) FROM conn_observations_taken").unwrap();
        assert_eq!(noted.scalar::<i64>().await.unwrap(), Some(6), "no other");
    }

    /// What is true of a chat now counts each time it is told, also after an extension refused it for too long.
    #[laravel::test(app = crate::testing::testing)]
    async fn what_is_true_now_is_given_to_the_extensions_each_time() {
        let [id, _] = instances().await;
        let chats = Chats::default();
        let calls = AtomicUsize::new(0);
        let now = conn::Observation {
            event: conn::Event::Current {
                run_id: "r1".into(),
                standing: conn::Standing::Running,
                requests: Vec::new(),
            },
            ..observation(id, "now")
        };
        let now_told = as_told(&now);
        for attempt in 1..=2 * HOOK_DELIVERIES {
            let over = chats.over_bus("n1", &now_told, extension(&calls, Ok(false)));
            let dropped = attempt % HOOK_DELIVERIES == 0;
            assert_eq!(over.await.unwrap(), dropped, "{attempt}");
        }
        for _ in 0..3 {
            let over = chats.over_bus("n1", &now_told, extension(&calls, Ok(true)));
            assert!(over.await.unwrap());
        }
        let all = usize::try_from(2 * HOOK_DELIVERIES + 3).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), all);
        let noted = db::sql("SELECT count(*) FROM conn_observations_taken").unwrap();
        assert_eq!(noted.scalar::<i64>().await.unwrap(), Some(0));
    }

    /// A thread that nobody touched for long is told again when its agent starts anew, whatever else the Instance did since.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_old_observation_stays_known_as_long_as_its_instance() {
        let [id, _] = instances().await;
        let chats = Chats::default();
        let calls = AtomicUsize::new(0);
        let on = |thread: &str| conn::Observation {
            thread_id: thread.into(),
            ..observation(id, &format!("{thread}:turn_finished:r1"))
        };
        let [old, new] = ["thread-a", "thread-b"].map(on);
        let taken = chats.once("n1", &old, extension(&calls, Ok(true)));
        assert!(taken.await.unwrap());
        let aged = db::sql("UPDATE conn_observations_taken SET taken_at = ?1").unwrap();
        let long_ago = chrono::Utc::now() - chrono::TimeDelta::days(400);
        let aged = aged.bind(db::ts(long_ago)).update().await.unwrap();
        assert_eq!(aged, 1);
        let taken = chats.once("n1", &new, extension(&calls, Ok(true)));
        assert!(taken.await.unwrap());
        assert_eq!(calls.swap(0, Ordering::SeqCst), 2);

        let again = conn::Observation {
            initial: true,
            occurred_at: chrono::Utc::now(),
            ..old
        };
        let again_told = as_told(&again);
        let over_nats = chats.once("n1", &again, extension(&calls, Ok(true)));
        assert!(over_nats.await.unwrap());
        let over_bus = chats.over_bus("n1", &again_told, extension(&calls, Ok(true)));
        assert!(over_bus.await.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    /// The acknowledgement of an observation gets lost, so JetStream delivers it again, also to the next run of the Hub. The
    /// agent did not hear that it was stored either, and publishes it once more, which is another message.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_lost_acknowledgement_does_not_repeat_an_observation() {
        let [id, _] = instances().await;
        crate::testing::ensure_node("node-1").await;
        let payload = serde_json::to_vec(&observation(id, "a")).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut acks = Vec::new();
        for hub in [
            &[(1, 1), (1, 2), (1, 3), (2, 1)][..],
            &[(1, 4), (2, 2), (3, 1)],
        ] {
            let (send, receive) = futures::channel::mpsc::unbounded::<Result<Fake, String>>();
            let chats = Arc::new(Chats::default());
            let seen = Arc::clone(&calls);
            let relay = laravel::task::spawn(super::relay_with(
                receive,
                HELD_TIMEOUT,
                |err: &String| jetstream::classify_status_text(err),
                move |node, observation| {
                    let (chats, calls) = (Arc::clone(&chats), Arc::clone(&seen));
                    async move {
                        // The first time an extension is not there.
                        let taken = calls.load(Ordering::SeqCst) > 0;
                        let deliver = extension(&calls, Ok(taken));
                        chats.once(&node, &observation, deliver).await
                    }
                },
            ));
            for (sequence, deliveries) in hub {
                let (message, recorder) = delivery(*sequence, *deliveries, payload.clone());
                send.unbounded_send(Ok(message)).unwrap();
                until("it is settled", || !recorder.sent().is_empty()).await;
                acks.extend(recorder.sent());
            }
            drop(send);
            relay.await.unwrap().unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2, "refused once, taken once");
        let refused = Sent::Nak(Some(REDELIVER_AFTER));
        assert_eq!((acks.len(), &acks[0]), (7, &refused));
        assert!(!acks[1..].contains(&refused), "{acks:?}");
    }

    /// As with JetStream, a node tells a refused one again, and the last refusal drops it.
    #[laravel::test(app = crate::testing::testing)]
    async fn an_observation_that_is_refused_over_the_bus_is_dropped_in_the_end() {
        let [id, _] = instances().await;
        let chats = Chats::default();
        let [refused, taken] = ["a", "b"].map(|event| observation(id, event));
        let refused_told = as_told(&refused);
        let taken_told = as_told(&taken);
        let calls = AtomicUsize::new(0);
        for attempt in 1..=HOOK_DELIVERIES {
            let answer = if attempt == 1 {
                Err(anyhow::anyhow!("the database is locked"))
            } else {
                Ok(false)
            };
            let over = chats
                .over_bus("n1", &refused_told, extension(&calls, answer))
                .await;
            assert_eq!(over.unwrap(), attempt == HOOK_DELIVERIES, "{attempt}");
        }
        let over = chats.over_bus("n1", &refused_told, extension(&calls, Ok(true)));
        assert!(over.await.unwrap());
        assert_eq!(calls.swap(0, Ordering::SeqCst), 5, "it is over");
        // Nobody took it, so what JetStream has of it is still worth a try.
        let over = chats.once("n1", &refused, extension(&calls, Ok(true)));
        assert!(over.await.unwrap());
        assert_eq!(calls.swap(0, Ordering::SeqCst), 1);

        for (answer, over) in [(false, false), (true, true), (true, true)] {
            let got = chats.over_bus("n1", &taken_told, extension(&calls, Ok(answer)));
            assert_eq!(got.await.unwrap(), over);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    /// The node waits no longer for its answer while the extensions are at an observation. They finish, and the node's repeat
    /// finds that they took it.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_call_that_is_cancelled_does_not_lose_what_became_of_it() {
        let [id, _] = instances().await;
        let chats = Arc::new(Chats::default());
        let calls = Arc::new(AtomicUsize::new(0));
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let one = observation(id, "a");
        let seen = Arc::clone(&calls);
        let one_told = as_told(&one);
        let call =
            Arc::clone(&chats).to_the_end("n1".into(), one_told.clone(), |_, _| async move {
                seen.fetch_add(1, Ordering::SeqCst);
                finished.await?;
                Ok(true)
            });
        let cancelled = tokio::time::timeout(Duration::from_millis(100), call).await;
        assert!(cancelled.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let again = chats.over_bus("n1", &one_told, extension(&calls, Ok(true)));
        let (taken, ()) = tokio::join!(again, async { finish.send(()).unwrap() });
        assert!(taken.unwrap());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn the_bus_takes_an_observation_only_from_the_node_it_comes_from(
        app: laravel::Application,
    ) {
        use crate::asks::{INVALID, UNKNOWN_NODE};
        let state = (*crate::testing::state(&app).await).clone();
        answer_chats(&state);
        answer_inventory(&state);
        let id = crate::testing::instance("shop").await.unsigned_abs();
        db::set_nats_key("n1", "key").await.unwrap();
        let ask = async |what: &str, node: &str, payload: Vec<u8>| {
            let answer = state.asks.test_ask(what, node, payload).await;
            answer.map_err(|refusal| {
                assert!(!refusal.message.contains("synthetic-secret"), "{refusal}");
                refusal.code
            })
        };
        let chat = serde_json::to_vec(&observation(id, "a")).unwrap();
        assert_eq!(ask(ask::CHAT, "n1", chat.clone()).await.unwrap(), "null");
        let stranger = ask(ask::CHAT, "stranger", chat).await;
        assert_eq!(stranger.unwrap_err(), UNKNOWN_NODE);
        let malformed = ask(ask::CHAT, "n1", b"synthetic-secret".to_vec()).await;
        assert_eq!(malformed.unwrap_err(), INVALID);
        let mut no_digest = serde_json::to_value(observation(id, "b")).unwrap();
        no_digest["whole"] = "synthetic-secret".into();
        let no_digest = ask(ask::CHAT, "n1", serde_json::to_vec(&no_digest).unwrap()).await;
        assert_eq!(no_digest.unwrap_err(), INVALID);
        let follows = ask(ask::CONN_INVENTORY, "n1", Vec::new()).await.unwrap();
        assert_eq!(follows, r#"{"instances":[]}"#);
    }

    async fn eventually(reached: impl AsyncFn() -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !reached().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("reached in time");
    }

    /// A Hub keeps the consumer it finds: one that started at a later observation keeps that start and its place, for the
    /// server refuses to change where a consumer started.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_observations_go_on_where_the_existing_consumer_stands() {
        use async_nats::jetstream::consumer;

        let nats = crate::bus::test_nats::Nats::start().await;
        let client = nats.connect().await;
        crate::bus::Bus::new(client.clone(), "orbit")
            .setup()
            .await
            .unwrap();
        let js = async_nats::jetstream::new(client.clone());
        let stream = js
            .get_stream(stream::conn_observations("orbit"))
            .await
            .unwrap();
        let store = async |event: &str| {
            js.publish(
                conn::observation_subject("orbit", "node-1"),
                serde_json::to_vec(&observation(7, event)).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        };
        for event in ["before-the-start", "waiting"] {
            store(event).await;
        }
        stream
            .create_consumer(consumer::pull::Config {
                durable_name: Some(stream::HUB_CONN.into()),
                deliver_policy: consumer::DeliverPolicy::ByStartSequence { start_sequence: 2 },
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: OBSERVATION_ACK_WAIT,
                max_ack_pending: 256,
                ..Default::default()
            })
            .await
            .unwrap();

        for event in ["waiting", "after-restart"] {
            if event != "waiting" {
                store(event).await;
            }
            let seen = Arc::new(Mutex::new(Vec::new()));
            let relay = tokio::spawn({
                let (client, seen) = (client.clone(), Arc::clone(&seen));
                async move {
                    let observations = open_observations(&client, "orbit").await.unwrap();
                    relay_observations(observations, move |_, observation| {
                        seen.lock().unwrap().push(observation.event_id);
                        async { Ok(true) }
                    })
                    .await
                }
            });
            eventually(async || {
                let info = stream.consumer_info(stream::HUB_CONN).await.unwrap();
                !seen.lock().unwrap().is_empty() && info.num_ack_pending == 0
            })
            .await;
            assert_eq!(*seen.lock().unwrap(), [event]);
            relay.abort();
            let _ = relay.await;
        }
    }

    /// Only the exact coded relay of a safe text keeps its code and text; every other error,
    /// including a malformed or oversized refusal, takes `conn.prompt_failed`.
    #[test]
    fn only_a_safe_coded_conn_refusal_keeps_its_code_and_text() {
        let text = "The Conn Server does not accept the task's model.";
        let refusal = task_refusal(&format!("tasks.model_refused: {text}")).unwrap();
        assert_eq!(
            (refusal.code, refusal.message.as_str()),
            (rpc::TASK_MODEL_REFUSED, text)
        );
        let refusal = task_refusal(&format!("tasks.effort_refused: {text}")).unwrap();
        assert_eq!(
            (refusal.code, refusal.message.as_str()),
            (rpc::TASK_EFFORT_REFUSED, text)
        );

        // 512 bytes qualify, with a multibyte character ending exactly on the bound.
        let at_bound = format!("{}é", "a".repeat(510));
        assert_eq!(at_bound.len(), 512);
        let refusal = task_refusal(&format!("tasks.effort_refused: {at_bound}")).unwrap();
        assert_eq!(refusal.message, at_bound);

        let over = format!("{}é", "a".repeat(511));
        for message in [
            format!("tasks.model_refused: {over}"),
            format!("tasks.model_refused: {}", "a".repeat(513)),
            "tasks.model_refused: ".into(),
            "tasks.model_refused:    ".into(),
            format!("tasks.model_refused: {text}\nsecond line"),
            format!("tasks.model_refused: {text}\u{7}"),
            format!("tasks.model_refused: {text}\u{2028}"),
            format!("tasks.model_refused:{text}"),
            format!("tasks.model_refused {text}"),
            format!("model_refused {text}"),
            format!("conn.unavailable: tasks.model_refused: {text}"),
            format!("tasks.invalid_request: {text}"),
            "conn.prompt_refused: Conn refused conn_thread_launch".into(),
            "node mac has no agent that answers calls".into(),
        ] {
            assert!(task_refusal(&message).is_none(), "{message:?}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn require_approved_clis_scopes_to_provider_and_allows_canary_upgrade(
        app: laravel::Application,
    ) {
        use crate::db::provider_approval::{self, Approval, First};
        use chrono::Utc;
        use orbit_proto::provider_cli::{ApprovedSet, Report};

        let state = crate::testing::state(&app).await;
        db::insert_node("sabre", "10.44.0.10", &[], Utc::now())
            .await
            .unwrap();
        db::sql("UPDATE nodes SET platform = 'linux' WHERE name = 'sabre'")
            .unwrap()
            .update()
            .await
            .unwrap();

        let holds = |set: &ApprovedSet| {
            let report = Report {
                approved: Some(set.digest()),
                held: Some(Box::new(set.clone())),
                active: set.versions(),
                ..Report::default()
            };
            let observed = serde_json::json!({
                "node": "sabre",
                "observed_at": Utc::now(),
                "roles": {},
                "tools": {},
                "settings": "s",
                "role_settings": orbit_proto::RoleSettings::default().digest(),
                "provider_clis": report,
            });
            state
                .node_states
                .record(serde_json::from_value(observed).unwrap(), Utc::now());
        };

        let fleet = ApprovedSet::core().without_linux_arm64();
        let mut agy_grok_bump = fleet.clone();
        agy_grok_bump.agy.version = "9.9.9".into();
        agy_grok_bump.grok.version = "9.9.9".into();
        let mut codex_bump = fleet.clone();
        codex_bump.codex.version = "9.9.9".into();

        // 1. Canary upgrading agy+grok: codex/claudeAgent unchanged, AND canary still holds proven fleet set.
        provider_approval::store(&Approval {
            clis: Some(fleet.clone()),
            first: Some(First {
                node: "sabre".into(),
                clis: agy_grok_bump.clone(),
            }),
            ..Approval::default()
        })
        .await
        .unwrap();
        holds(&fleet);
        require_approved_clis(&state, "sabre", "codex")
            .await
            .unwrap();
        require_approved_clis(&state, "sabre", "claudeAgent")
            .await
            .unwrap();
        require_approved_clis(&state, "sabre", "antigravity")
            .await
            .unwrap();
        require_approved_clis(&state, "sabre", "codex-work")
            .await
            .unwrap();

        // 2. Canary upgrading codex: while sabre still holds the proven fleet codex release, codex is allowed.
        provider_approval::store(&Approval {
            clis: Some(fleet.clone()),
            first: Some(First {
                node: "sabre".into(),
                clis: codex_bump.clone(),
            }),
            ..Approval::default()
        })
        .await
        .unwrap();
        holds(&fleet);
        require_approved_clis(&state, "sabre", "codex")
            .await
            .unwrap();

        // 3. Canary aborted/reverted (`first = None`): sabre holding unproven `codex_bump` must wait for codex
        //    and custom provider instances, while unchanged `claudeAgent` is still allowed.
        provider_approval::store(&Approval {
            clis: Some(fleet.clone()),
            first: None,
            ..Approval::default()
        })
        .await
        .unwrap();
        holds(&codex_bump);
        let err = require_approved_clis(&state, "sabre", "codex")
            .await
            .unwrap_err();
        assert!(
            err.message.starts_with(
                "conn.provider_cli_missing: sabre does not hold the approved codex CLI yet"
            ),
            "{}",
            err.message
        );
        let custom_err = require_approved_clis(&state, "sabre", "codex-work")
            .await
            .unwrap_err();
        assert!(
            custom_err.message.starts_with(
                "conn.provider_cli_missing: sabre does not hold the approved provider CLIs yet"
            ),
            "{}",
            custom_err.message
        );
        require_approved_clis(&state, "sabre", "claudeAgent")
            .await
            .unwrap();

        // 4. Fleet rolled out `agy_grok_bump` while sabre was away: codex/claudeAgent pass, agy/grok refuse.
        provider_approval::store(&Approval {
            clis: Some(agy_grok_bump.clone()),
            first: None,
            ..Approval::default()
        })
        .await
        .unwrap();
        holds(&fleet);
        require_approved_clis(&state, "sabre", "codex")
            .await
            .unwrap();
        require_approved_clis(&state, "sabre", "claudeAgent")
            .await
            .unwrap();
        let agy_err = require_approved_clis(&state, "sabre", "antigravity")
            .await
            .unwrap_err();
        assert!(
            agy_err.message.starts_with(
                "conn.provider_cli_missing: sabre does not hold the approved agy CLI yet"
            ),
            "{}",
            agy_err.message
        );
    }
}
