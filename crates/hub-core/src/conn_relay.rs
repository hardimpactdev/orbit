//! The Hub owns the Conn relay inventory. Extensions opt in by Instance ID.

pub mod catalog;

use std::{collections::HashSet, time::Duration};

use bytes::Bytes;
use orbit_bus_proto::Refusal as BusRefusal;
use orbit_extension::{AcceptedTaskTurn, Extension, HostResult, Refusal};
use orbit_proto::{
    ask, conn,
    rpc::{
        self, TaskHistory, TaskHistoryReply, TaskMetrics, TaskMetricsReply, TaskReceipt, TaskTurn,
        TaskWork,
    },
};

use crate::asks::{self, Failure};
use crate::{AppState, api, db, extensions};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(50);
const METRICS_TIMEOUT: Duration = Duration::from_secs(10);
const RECEIPT_TIMEOUT: Duration = Duration::from_secs(10);
/// A `task.work` call: the Orbit Agent's own 20 s deadline for the session and Conn Server's read, and a little more.
const WORK_TIMEOUT: Duration = Duration::from_secs(25);
/// A `task.history` call: the Orbit Agent's own 25 s deadline for the session and Conn's pages, and a little more.
const HISTORY_TIMEOUT: Duration = Duration::from_secs(30);

/// Answers the nodes from now on which Instances' chats they follow.
pub fn answer_inventory(state: &AppState) {
    state.asks.on(ask::CONN_INVENTORY, async |node: String, _| {
        Ok::<_, Failure>(inventory(&node).await?)
    });
}

/// Takes the nodes' chats from now on. The Hub starts this once the extensions reconciled their interrupted Operations.
///
/// The answer comes after every extension took the report. Otherwise the node tells the chat again a few times, as it is
/// then: an extension can refuse for a moment, such as while another change holds the task.
pub fn answer_chats(state: &AppState) {
    state
        .asks
        .on(ask::CHAT, async |node: String, payload: Bytes| {
            let chat: conn::Chat = asks::read(&payload)?;
            if !chat.is_valid() {
                return Err(BusRefusal::new(asks::INVALID, "the report is not of one chat").into());
            }
            if chat_observed(&node, &chat).await? {
                Ok(())
            } else {
                Err(Failure::Failed("an extension refused the chat".into()))
            }
        });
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
                        WHERE i.node = ?1 AND i.status = 'active' AND i.power = 'awake' ORDER BY i.id")?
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

/// Route by the owner environment, independently of the capture's destination.
pub(crate) async fn annotation_deliver(
    state: &AppState,
    call: &mut rpc::AnnotationDeliver,
) -> db::Result<Result<rpc::AnnotationDeliverReply, String>> {
    let Some(node) = db::conn::serving_node(&call.environment_id).await? else {
        return Ok(Err("conn.node_unavailable".into()));
    };
    call.instance_id = db::conn::by_environment(&call.environment_id)
        .await?
        .map(|env| u64::try_from(env.instance_id))
        .transpose()
        .map_err(|_| laravel::Error::msg("invalid Instance ID"))?;
    Ok(state
        .bus
        .call_retrying(
            &node,
            call,
            PROMPT_TIMEOUT,
            crate::operations::call_retry_window(state, &node),
        )
        .await)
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
    let target = target(call.instance_id).await?;
    if starts_agent(&call.target) {
        require_approved_clis(state, &target.node).await?;
    }
    let retry = crate::operations::call_retry_window(state, &target.node);
    if matches!(call.target, rpc::TaskTurnTarget::Review { .. }) {
        review_support(
            state
                .bus
                .call_answer_retrying(
                    &target.node,
                    &rpc::TaskReviewReady {},
                    PROMPT_TIMEOUT,
                    retry,
                )
                .await,
        )?;
    }
    let reply = state
        .bus
        .call_retrying(&target.node, call, PROMPT_TIMEOUT, retry)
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

/// Whether a turn picks the provider its thread runs on. A running thread keeps the CLI it has.
fn starts_agent(target: &rpc::TaskTurnTarget) -> bool {
    match target {
        rpc::TaskTurnTarget::Review { target, .. } => starts_agent(target),
        rpc::TaskTurnTarget::New { .. } | rpc::TaskTurnTarget::Configure { .. } => true,
        rpc::TaskTurnTarget::Existing { .. } => false,
    }
}

/// Refuses a turn that starts an agent on a Linux node that does not hold the provider CLIs the Hub approves for it
/// now. Such a node missed a rollout: its Agent compares only with the set it holds, and starts the withdrawn CLI. The
/// Agent then checks that the set is active. A VM on a Mac runs its template's CLIs, which a task start checks.
async fn require_approved_clis(state: &AppState, node: &str) -> HostResult<()> {
    let linux = db::get_node(node)
        .await
        .map_err(api::ApiError::from)?
        .is_some_and(|node| node.platform == "linux");
    if !linux {
        return Ok(());
    }
    // Before the Hub knows its baseline no order carries a set, so there is none to hold.
    let Some(approved) = db::provider_approval::of(node)
        .await
        .map_err(api::ApiError::from)?
    else {
        return Ok(());
    };
    // The state bucket keeps the last report of a node that was away. Only a node that never reported has none, and its
    // Agent then decides alone.
    let Some(report) = state.node_states.latest(node) else {
        return Ok(());
    };
    let held = report.provider_clis.and_then(|clis| clis.approved);
    if held == Some(approved.digest()) {
        return Ok(());
    }
    Err(Refusal::new(
        502,
        "conn.prompt_failed",
        format!("conn.provider_cli_missing: {node} does not hold the approved provider CLIs yet"),
    ))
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
    let target = target(call.instance_id).await?;
    if target.environment_id != environment_id {
        return Err(unavailable());
    }
    state
        .bus
        .call_retrying(
            &target.node,
            call,
            METRICS_TIMEOUT,
            crate::operations::call_retry_window(state, &target.node),
        )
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
    let target = target(call.instance_id).await?;
    if target.environment_id != environment_id {
        return Err(unavailable());
    }
    state
        .bus
        .call(&target.node, call, HISTORY_TIMEOUT)
        .await
        .map_err(|message| Refusal::new(502, "conn.history_failed", message))
}

/// Reads one receipt on the node of an active restricted Instance. A node that does not answer is a refusal, never a
/// missing receipt.
pub async fn receipt(state: &AppState, call: &TaskReceipt) -> HostResult<conn::ReceiptFile> {
    let target = target(call.instance_id).await?;
    state
        .bus
        .call(&target.node, call, RECEIPT_TIMEOUT)
        .await
        .map_err(|message| Refusal::new(502, "conn.receipt_failed", message))
}

/// Reads Conn Server's unsaved-work snapshot of an awake restricted Instance from its node. The Orbit Agent finds the
/// Instance's Conn session itself, so only the node is needed here; an Instance without a Conn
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
    state
        .bus
        .call(&instance.node, call, WORK_TIMEOUT)
        .await
        .map_err(|message| Refusal::new(502, "conn.work_failed", message))
}

struct Target {
    node: String,
    environment_node: String,
    environment_id: String,
}

/// Check the same local records as a turn, without contacting the agent.
pub(crate) async fn task_environment(state: &AppState, id: i64) -> HostResult<Option<String>> {
    let target = target(u64::try_from(id).map_err(|_| unavailable())?).await?;
    Ok((state.presence.is_online(&target.node)
        && target.environment_node == target.node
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
        "SELECT i.id, i.node, c.environment_id
         FROM instances i
         JOIN instance_restricted_guests g ON g.instance_id = i.id
         JOIN conn_environments c ON c.instance_id = i.id AND c.node = i.node
         JOIN nodes n ON n.name = i.node AND n.seal_key IS NOT NULL
         WHERE i.id IN (SELECT value FROM json_each(?1)) AND i.kind <> ?3 AND i.status = ?4 AND i.power = ?5
           AND trim(coalesce(c.environment_id, '')) <> ''
           AND (i.node = ?2 OR EXISTS (
               SELECT 1 FROM node_access a WHERE a.consumer = ?2 AND a.serving = i.node))",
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

async fn target(instance_id: u64) -> HostResult<Target> {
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
        node: instance.node,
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

/// Hands a chat of `node` to the enabled extensions. Answers whether each of them took all of it. What follows a part that
/// was refused waits for the next report, so an extension sees a chat only in its order.
///
/// # Errors
/// The records could not be read.
pub async fn chat_observed(node: &str, chat: &conn::Chat) -> anyhow::Result<bool> {
    let mut taken = true;
    for observation in chat.observations() {
        // One that is refused holds up none of the others: a question counts, whatever becomes of the end before it.
        taken &= deliver(node, observation).await?;
    }
    Ok(taken)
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
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::BoxFuture;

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

    fn observation(event_id: &str, event: conn::Event) -> conn::Observation {
        conn::Observation {
            instance_id: 7,
            event_id: event_id.into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: chrono::Utc::now(),
            initial: false,
            event,
        }
    }

    /// Every extension gets the observation, whatever another one says, and the node learns that one refused it.
    #[tokio::test]
    async fn a_refusing_extension_keeps_nothing_from_the_others() {
        let observation = observation(
            "ended",
            conn::Event::TurnFinished {
                run_id: "run".into(),
            },
        );
        let (refusing, healthy) = (Hook::new("refusing", true), Hook::new("healthy", false));
        let hooks = [&refusing as &dyn Extension, &healthy];
        assert!(!notify(hooks.into_iter(), &observation).await);
        assert_eq!(refusing.seen.load(Ordering::SeqCst), 1);
        assert_eq!(healthy.seen.load(Ordering::SeqCst), 1);
        assert!(notify([&healthy as &dyn Extension].into_iter(), &observation).await);
    }

    #[test]
    fn a_report_is_of_one_chat_and_each_part_is_in_its_place() {
        let part = |id: &str, event| observation(id, event);
        let question = || conn::Event::Input {
            request_id: "q".into(),
            run_id: Some("run".into()),
        };
        let chat = conn::Chat {
            ended: vec![part(
                "end",
                conn::Event::TurnFinished {
                    run_id: "run".into(),
                },
            )],
            open: vec![part("q", question())],
            now: part(
                "open",
                conn::Event::Open {
                    requests: vec!["q".into()],
                },
            ),
        };
        assert!(chat.is_valid());
        let order: Vec<_> = chat
            .observations()
            .map(|part| part.event_id.as_str())
            .collect();
        assert_eq!(order, ["end", "q", "open"]);
        let changed = |change: fn(&mut conn::Chat)| {
            let mut other = chat.clone();
            change(&mut other);
            other.is_valid()
        };
        assert!(!changed(|chat| chat.open[0].thread_id = "other".into()));
        assert!(!changed(|chat| chat.ended[0].instance_id = 8));
        assert!(!changed(|chat| chat.ended.push(chat.open[0].clone())));
        assert!(!changed(|chat| chat.now = chat.open[0].clone()));
    }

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
}
