//! The Hub's end of the message bus: orders, calls and notices to its nodes.
//!
//! - An order ([`Bus::send`]) is one signed call that stays open until its action ended. The Hub calls again with the same
//!   order id until it has the answer or the order expired: after a lost connection, a restart of the node's agent or its
//!   own. The node's journal answers what ran already, and an order that still runs is joined, so nothing runs twice.
//! - A call ([`Bus::call`], [`orbit_proto::rpc`]) reads a node's state or signals it. Nothing remembers it.
//! - A notice ([`Bus::notify`]) says that something changed. Nothing tells whether it arrived: a node asks for all of its
//!   state again whenever it connects, and whenever the Hub came back.
//!
//! Orders and calls can hold passwords. Nothing here logs one, or puts one into an error.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use orbit_bus_client::client::LogReader;
use orbit_bus_client::{Client, Error};
use orbit_bus_proto::fleet::{self, Notice};
use orbit_bus_proto::{Endpoint, Refusal, code};
use orbit_proto::{ActionError, ActionResult, Order, rpc};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The first and the longest pause before an order is called again.
const ORDER_RETRY: Duration = Duration::from_millis(250);
const ORDER_RETRY_MAX: Duration = Duration::from_secs(5);
/// How long the Hub asks once what became of an order.
const OUTCOME_WAIT: Duration = Duration::from_secs(30);
/// Maximum retry budget for transient `NoResponders` on a node that is online or undergoing a
/// node-level operation (such as an `orbit-agent` self-update swap).
pub const NO_RESPONDERS_RETRY_BUDGET: Duration = Duration::from_secs(15);
/// Initial backoff after `NoResponders` before retrying an RPC.
const NO_RESPONDERS_INITIAL_BACKOFF: Duration = Duration::from_millis(250);
/// Cap on the base backoff delay between `NoResponders` retries.
const NO_RESPONDERS_MAX_BACKOFF: Duration = Duration::from_secs(2);

/// The Hub's end of the bus.
#[derive(Default)]
pub struct Bus {
    /// The connection; none before the Hub knows where the bus is. A bus that moves replaces it.
    client: RwLock<Option<(Client, Endpoint)>>,
    /// The Hub stops and left the bus for good.
    closed: AtomicBool,
    follows: Follows,
    /// Tests: the agent that takes every order and call in place of the bus.
    #[cfg(any(test, feature = "test-fixtures"))]
    agent: Option<std::sync::Arc<fake::Agent>>,
    #[cfg(any(test, feature = "test-fixtures"))]
    call_delay: Duration,
    /// Tests: where the bus at an address of the records really listens.
    #[cfg(any(test, feature = "test-fixtures"))]
    listening: std::sync::Mutex<std::collections::HashMap<String, Endpoint>>,
}

/// The live logs that may still be followed.
struct Follows(Arc<Semaphore>);

impl Default for Follows {
    fn default() -> Self {
        Self(Arc::new(Semaphore::new(crate::logs::MAX_FOLLOWS)))
    }
}

/// Whether the order's answer may still come: the node, the bus or the connection is away, or the node could not write its
/// journal. Everything else is an answer.
fn comes_back(error: &Error) -> bool {
    match error {
        Error::Lost(_) => true,
        Error::Frame(_) => false,
        Error::Refused(refusal) => matches!(
            refusal.code.as_str(),
            code::NO_SERVICE
                | code::SERVICE_LOST
                | code::SHUTDOWN
                | code::REPLACED
                | code::QUOTA
                | orbit_proto::ORDER_UNAVAILABLE
        ),
    }
}

fn timed_out(node: &str, wait: Duration) -> ActionError {
    ActionError::coded(
        "operation.timed_out",
        format_args!("node {node} did not answer within {}s", wait.as_secs()),
    )
}

/// What a call's failure on the bus means to its caller.
fn call_error(error: Error) -> rpc::CallError {
    match error {
        Error::Refused(Refusal { code, .. }) if code == code::NO_SERVICE => {
            rpc::CallError::NoResponders
        }
        Error::Refused(Refusal { code, .. }) if code == code::TIMEOUT => rpc::CallError::TimedOut,
        other => rpc::CallError::Failed(other.to_string()),
    }
}

impl Bus {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Uses `client`, which dials the bus at `endpoint`, from now on, and answers the one before. Orders that wait go on with
    /// the new one.
    pub fn connect(&self, client: Client, endpoint: Endpoint) -> Option<Client> {
        self.client
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace((client, endpoint))
            .map(|(former, _)| former)
    }

    /// Tests: the bus at `address` of the records listens at `endpoint`.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub fn listens(&self, address: &str, endpoint: Endpoint) {
        let mut listening = self.listening.lock().expect("no test panicked with it");
        listening.insert(address.to_owned(), endpoint);
    }

    /// Tests: what to dial for `endpoint` of the records.
    #[cfg(any(test, feature = "test-fixtures"))]
    pub(crate) fn dialed(&self, endpoint: Endpoint) -> Endpoint {
        let listening = self.listening.lock().expect("no test panicked with it");
        listening.get(&endpoint.host).cloned().unwrap_or(endpoint)
    }

    /// The connection, when the Hub knows where the bus is.
    pub fn client(&self) -> Option<Client> {
        self.connection().map(|(client, _)| client)
    }

    /// The connection, and the address of the bus it is to.
    pub fn connection(&self) -> Option<(Client, Endpoint)> {
        self.client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Leaves the bus, so that its nodes learn now that the Hub is away, and another Hub takes over cleanly. A call fails at
    /// once from now on: whoever still waits for one holds up the Hub's stop. The next Hub goes on with the orders.
    pub async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let client = self
            .client
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some((client, _)) = client {
            client.close().await;
        }
    }

    async fn ask(&self, subject: &str, payload: Bytes, limit: Duration) -> Result<Bytes, Error> {
        match self.client() {
            Some(client) => client.call(subject, payload, limit).await,
            None if self.closed.load(Ordering::Acquire) => {
                Err(Refusal::new(code::SHUTDOWN, "the Hub stops").into())
            }
            None => Err(Refusal::new(code::NO_SERVICE, "the Hub has no bus yet").into()),
        }
    }

    /// Room for one more live log; none when the Hub follows as many as it may.
    pub(crate) fn follow_slot(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.follows.0).try_acquire_owned().ok()
    }

    /// Opens the live log `subject`.
    ///
    /// # Errors
    /// The bus is away. A refusal of the log comes with its first part.
    pub async fn open_log(&self, subject: &str, payload: Bytes) -> Result<LogReader, Error> {
        match self.client() {
            Some(client) => client.open_log(subject, payload).await,
            None => Err(Refusal::new(code::NO_SERVICE, "the Hub has no bus yet").into()),
        }
    }

    /// Tells `node` that something changed.
    pub async fn notify(&self, node: &str, notice: Notice) {
        let Some(client) = self.client() else {
            return;
        };
        let subject = notice.subject(node);
        if let Err(error) = client.publish(&subject, Bytes::new()).await {
            // The node asks for everything once the connection is back.
            tracing::debug!(%error, %subject, "a notice was not sent");
        }
    }

    /// [`Self::notify`] for every node that is online. The others ask for everything when they connect.
    pub async fn notify_all(&self, state: &crate::AppState, notice: Notice) {
        for node in state.presence.online() {
            self.notify(&node, notice).await;
        }
    }

    /// Tells people's apps that something changed.
    pub async fn tell_apps(&self, notice: &impl serde::Serialize) {
        let (Some(client), Ok(payload)) = (self.client(), serde_json::to_vec(notice)) else {
            return;
        };
        if let Err(error) = client.publish(fleet::CONN_EVENTS, payload.into()).await {
            tracing::debug!(%error, "a notice for the apps was not sent");
        }
    }

    /// Sends `order` to `node` and waits up to `wait` for its result.
    pub async fn send(
        &self,
        node: &str,
        order: &Order,
        wait: Duration,
    ) -> Result<ActionResult, ActionError> {
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(agent) = &self.agent {
            let answer = agent.wait_for(node, &order.id);
            if let Some(result) = agent.take(node, order) {
                agent.deliver(node, &order.id, result);
            }
            return fake::answered(node, wait, answer).await;
        }
        let signed = crate::bus_orders::sign(node, order).await?;
        let payload = Bytes::from_owner(signed);
        let subject = fleet::to_node(node, fleet::ORDER);
        let deadline = tokio::time::Instant::now() + wait;
        let mut pause = ORDER_RETRY;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(timed_out(node, wait));
            }
            let started = tokio::time::Instant::now();
            match self.ask(&subject, payload.clone(), left).await {
                Ok(answer) => {
                    return serde_json::from_slice(&answer).map_err(|_| {
                        ActionError::coded(
                            "order.answer_invalid",
                            format_args!("node {node} answered order {} with no result", order.id),
                        )
                    });
                }
                Err(error) if comes_back(&error) => {
                    tracing::debug!(%error, %node, order = %order.id, "the order has no answer yet; calling again");
                    // A call that was open for a while was no failure to reach the node.
                    if started.elapsed() > ORDER_RETRY_MAX {
                        pause = ORDER_RETRY;
                    }
                    tokio::time::sleep(jittered_backoff(pause).min(left)).await;
                    pause = (pause * 2).min(ORDER_RETRY_MAX);
                }
                Err(Error::Refused(refusal)) if refusal.code == code::TIMEOUT => {
                    return Err(timed_out(node, wait));
                }
                Err(Error::Refused(refusal)) => {
                    return Err(ActionError::coded(&refusal.code, refusal.message));
                }
                Err(error) => return Err(ActionError::coded("order.not_sent", error)),
            }
        }
    }

    /// Waits up to `wait` for the result of `order_id`, which `node` got earlier. Sends no order, so nothing starts.
    pub async fn wait_receipt(
        &self,
        node: &str,
        order_id: &str,
        wait: Duration,
    ) -> Result<ActionResult, ActionError> {
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(agent) = &self.agent {
            return fake::answered(node, wait, agent.wait_for(node, order_id)).await;
        }
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(timed_out(node, wait));
            }
            let limit = left.min(OUTCOME_WAIT);
            let call = rpc::OrderOutcome {
                id: order_id.to_owned(),
                wait_seconds: limit.as_secs().saturating_sub(5),
            };
            if let Ok(rpc::OrderOutcomeReply::Ended(result)) = self.call(node, &call, limit).await {
                return Ok(result);
            }
            tokio::time::sleep(jittered_backoff(NO_RESPONDERS_MAX_BACKOFF).min(left)).await;
        }
    }

    /// Sends `call` to `node` and waits up to `wait` for its answer. A node that is down answers at once that no agent
    /// listens.
    pub async fn call<C: rpc::Call>(
        &self,
        node: &str,
        call: &C,
        wait: Duration,
    ) -> Result<C::Reply, String> {
        self.call_retrying(node, call, wait, Duration::ZERO).await
    }

    /// Sends `call` to `node`, retrying transient [`rpc::CallError::NoResponders`] within
    /// `retry_budget` (capped by `wait`) using short jittered backoff (`250ms -> 500ms -> 1s -> 2s`).
    ///
    /// Timeouts, transport failures, and agent errors are never retried.
    pub async fn call_retrying<C: rpc::Call>(
        &self,
        node: &str,
        call: &C,
        wait: Duration,
        retry_budget: Duration,
    ) -> Result<C::Reply, String> {
        match self
            .call_answer_retrying(node, call, wait, retry_budget)
            .await
        {
            Ok(answer) => answer.into_result(),
            Err(rpc::CallError::NoResponders) => {
                Err(format!("node {node} has no agent that answers calls"))
            }
            Err(rpc::CallError::TimedOut) => Err(format!(
                "node {node} did not answer within {}s",
                wait.as_secs()
            )),
            Err(rpc::CallError::Failed(err)) => {
                Err(format!("call {} on node {node}: {err}", C::KIND))
            }
        }
    }

    /// Sends a call, keeping transport errors distinct from answers from the agent.
    pub async fn call_answer<C: rpc::Call>(
        &self,
        node: &str,
        call: &C,
        wait: Duration,
    ) -> Result<rpc::Answer<C::Reply>, rpc::CallError> {
        self.call_answer_retrying(node, call, wait, Duration::ZERO)
            .await
    }

    /// Sends a call, retrying [`rpc::CallError::NoResponders`] within `retry_budget`
    /// (capped by `wait`) and never exceeding `wait`.
    pub async fn call_answer_retrying<C: rpc::Call>(
        &self,
        node: &str,
        call: &C,
        wait: Duration,
        retry_budget: Duration,
    ) -> Result<rpc::Answer<C::Reply>, rpc::CallError> {
        let request = rpc::Request::new(call)
            .map_err(|_| rpc::CallError::Failed(format!("the call {} is no JSON", C::KIND)))?;
        #[cfg(any(test, feature = "test-fixtures"))]
        if let Some(agent) = &self.agent {
            let req = &request;
            return retry_no_responders(
                wait,
                retry_budget,
                jittered_backoff,
                |remaining| async move {
                    if agent.take_call_no_responders() {
                        return Err(rpc::CallError::NoResponders);
                    }
                    tokio::time::timeout(remaining, async {
                        if !self.call_delay.is_zero() {
                            // Pause only while the call waits. SQLite needs live time to acquire connections.
                            struct ResumeClock;
                            impl Drop for ResumeClock {
                                fn drop(&mut self) {
                                    tokio::time::resume();
                                }
                            }
                            tokio::time::pause();
                            let _clock = ResumeClock;
                            tokio::time::sleep(self.call_delay).await;
                        }
                        rpc::Answer::from(agent.call::<C>(node, req))
                    })
                    .await
                    .map_err(|_| rpc::CallError::TimedOut)
                },
            )
            .await;
        }
        let payload = Bytes::from_owner(
            request
                .encode()
                .map_err(|_| rpc::CallError::Failed(format!("the call {} is no JSON", C::KIND)))?,
        );
        let subject = fleet::to_node(node, fleet::RPC);
        retry_no_responders(wait, retry_budget, jittered_backoff, |remaining| {
            let (payload, subject) = (payload.clone(), subject.as_str());
            async move {
                let answer = self
                    .ask(subject, payload, remaining)
                    .await
                    .map_err(call_error)?;
                serde_json::from_slice(&answer).map_err(|_| {
                    rpc::CallError::Failed(format!("the answer to {} is malformed", C::KIND))
                })
            }
        })
        .await
    }
}

#[cfg(any(test, feature = "test-fixtures"))]
impl Bus {
    /// Tests: `agent` takes every order this bus sends and answers it at once.
    #[must_use]
    pub fn with_agent(mut self, agent: std::sync::Arc<fake::Agent>) -> Self {
        self.agent = Some(agent);
        self
    }

    /// Tests: simulates an agent that needs time before it replies to a call.
    #[must_use]
    pub fn with_call_delay(mut self, delay: Duration) -> Self {
        self.call_delay = delay;
        self
    }

    /// Tests: the agent [`Bus::with_agent`] set.
    pub fn agent(&self) -> Option<&std::sync::Arc<fake::Agent>> {
        self.agent.as_ref()
    }

    /// Stops holding answers on the fake agent and gives those it held.
    pub fn release_held(&self) {
        if let Some(agent) = &self.agent {
            agent.hold(false);
            for (node, receipt) in agent.drain_pending() {
                agent.deliver(&node, &receipt.order, receipt.result);
            }
        }
    }

    /// Gives the one held answer to `order_id` while leaving all others held.
    pub fn release_order(&self, order_id: &str) -> bool {
        self.agent.as_ref().is_some_and(|agent| {
            agent
                .take_pending(order_id)
                .is_some_and(|(node, receipt)| agent.deliver(&node, order_id, receipt.result))
        })
    }

    /// Drops a held answer and whoever waits for it, as if the reply was lost for good, without waiting for the order's
    /// whole time.
    pub fn lose_order_reply(&self, order_id: &str) -> bool {
        self.agent.as_ref().is_some_and(|agent| {
            let _ = agent.take_pending(order_id);
            agent.forget_waiter(order_id)
        })
    }

    /// Gives a synthetic answer to whoever waits for the order (e.g. `wait_receipt`).
    pub fn deliver_receipt(&self, node: &str, receipt: fake::Receipt) -> bool {
        self.agent
            .as_ref()
            .is_some_and(|agent| agent.deliver(node, &receipt.order, receipt.result))
    }
}

/// Adds 0..25% jitter on top of `base` so concurrent callers retrying during an agent swap do not
/// stampede the agent at the exact same millisecond.
fn jittered_backoff(base: Duration) -> Duration {
    let max_jitter_ms = (base.as_millis() / 4) as u64;
    if max_jitter_ms == 0 {
        return base;
    }
    let sample = (uuid::Uuid::new_v4().as_u128() & 0xffff_ffff_ffff_ffff) as u64;
    base + Duration::from_millis(sample % (max_jitter_ms + 1))
}

/// Retries `send` on [`rpc::CallError::NoResponders`] with jittered exponential backoff
/// (`250ms -> 500ms -> 1s -> 2s`, capped at [`NO_RESPONDERS_MAX_BACKOFF`]) within
/// `retry_budget.min(wait)`, never exceeding `wait`.
///
/// `NoResponders` means that no agent got the call, so retrying is safe
/// for every RPC kind. Timeouts, transport failures, and agent answers return immediately.
async fn retry_no_responders<T, F, Fut>(
    wait: Duration,
    retry_budget: Duration,
    mut backoff_with_jitter: impl FnMut(Duration) -> Duration,
    mut send: F,
) -> Result<rpc::Answer<T>, rpc::CallError>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = Result<rpc::Answer<T>, rpc::CallError>>,
{
    let start = tokio::time::Instant::now();
    let call_deadline = start + wait;
    let retry_deadline = start + retry_budget.min(wait);
    let mut base_delay = NO_RESPONDERS_INITIAL_BACKOFF;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let remaining = call_deadline.saturating_duration_since(tokio::time::Instant::now());
        if attempt > 1 && remaining.is_zero() {
            return Err(rpc::CallError::NoResponders);
        }
        match send(remaining).await {
            Err(rpc::CallError::NoResponders) => {
                let retry_remaining =
                    retry_deadline.saturating_duration_since(tokio::time::Instant::now());
                if retry_remaining.is_zero() {
                    return Err(rpc::CallError::NoResponders);
                }
                let sleep_for = backoff_with_jitter(base_delay).min(retry_remaining);
                tracing::debug!(
                    attempt,
                    delay_ms = sleep_for.as_millis(),
                    retry_remaining_ms = retry_remaining.as_millis(),
                    "no agent serves calls; retrying within agent swap window"
                );
                if !sleep_for.is_zero() {
                    tokio::time::sleep(sleep_for).await;
                }
                base_delay = base_delay.saturating_mul(2).min(NO_RESPONDERS_MAX_BACKOFF);
            }
            other => return other,
        }
    }
}

/// Tests: an agent that keeps a results journal, as the real agent does, so an order sent again is answered from the journal and never runs twice.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod fake {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use orbit_proto::{ActionResult, Order, rpc};
    use serde_json::Value;
    use tokio::sync::{Notify, oneshot};

    /// The answer to one order.
    #[derive(Debug, Clone)]
    pub struct Receipt {
        pub order: String,
        pub result: ActionResult,
    }

    /// Whoever waits for an order's answer.
    struct Waiter {
        node: String,
        answer: oneshot::Sender<ActionResult>,
    }

    /// The answer, unless it is lost or takes longer than `wait`.
    pub(super) async fn answered(
        node: &str,
        wait: std::time::Duration,
        answer: oneshot::Receiver<ActionResult>,
    ) -> Result<ActionResult, orbit_proto::ActionError> {
        match tokio::time::timeout(wait, answer).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err("the order's reply was lost".into()),
            Err(_) => Err(super::timed_out(node, wait)),
        }
    }

    /// One order as the Hub sent it.
    #[derive(Debug, Clone)]
    pub struct WireOrder {
        pub node: String,
        pub order: Order,
    }

    /// One order the agent carried out.
    #[derive(Debug, Clone)]
    pub struct Run {
        pub node: String,
        pub order: String,
        pub kind: String,
        pub params: Value,
    }

    /// Each action's output, or its error.
    pub type Answer = fn(&str, &Value) -> Result<Value, orbit_proto::ActionError>;

    type Handler = dyn Fn(&str, &str, &Value) -> ActionResult + Send + Sync;

    pub struct Agent {
        answer: Box<Handler>,
        waiters: Mutex<HashMap<String, Waiter>>,
        /// Carry orders out but send no receipt, as when the Hub is gone before the receipt arrives.
        hold: AtomicBool,
        /// As `hold`, for orders of these kinds only.
        hold_kinds: Mutex<Vec<String>>,
        /// As `hold`, for the Nth (1-based) run of a given action kind.
        hold_nth_kinds: Mutex<HashMap<String, usize>>,
        /// Each order's kind and result, by id.
        journal: Mutex<HashMap<String, (String, ActionResult)>>,
        wire: Mutex<Vec<WireOrder>>,
        runs: Mutex<Vec<Run>>,
        resent: Mutex<Vec<String>>,
        pending: Mutex<Vec<(String, Receipt)>>,
        receipt_held: Notify,
        /// Each object the Hub moved between buckets, as `<from> -> <to>: <name>` ([`crate::objects`]).
        objects: Mutex<Vec<String>>,
        /// In-memory object bytes keyed by `(bucket, name)` for offline transfer tests.
        object_store: Mutex<HashMap<(String, String), Vec<u8>>>,
        /// Remaining RPC calls to answer with `CallError::NoResponders` before replying normally.
        call_no_responders: AtomicUsize,
    }

    /// An empty reply to a call of `kind`.
    fn empty_reply(kind: &str) -> Value {
        use orbit_proto::rpc::kind;
        match kind {
            kind::PROCESS_LOGS => serde_json::json!({"unit": "unit", "output": ""}),
            kind::TOOL_SCAN => serde_json::json!({"managers": []}),
            kind::DATABASE_QUERY => {
                serde_json::json!({"columns": [], "row_count": 0, "rows": [], "truncated": false})
            }
            // A Conn Server whose task checkout is clean: a test that ends a task reads no unsaved work unless it says so.
            kind::TASK_WORK => serde_json::json!({
                "readAt": "2026-01-01T00:00:00.000Z",
                "state": "clean",
                "truncated": false,
                "checkouts": [{
                    "path": orbit_proto::INSTANCE_WORKSPACE,
                    "projectId": "conn-project",
                    "threadIds": [],
                    "reason": null,
                    "work": {
                        "state": "clean", "branch": "task", "headCommit": null, "hasRemote": true,
                        "hasUpstream": false, "aheadOfUpstream": 0, "behindUpstream": 0, "stashes": 0,
                        "unpushed": {"count": 0, "head": 0, "branches": [], "commits": [], "truncated": false},
                        "uncommitted": {"files": 0, "insertions": 0, "deletions": 0, "paths": [], "truncated": false}
                    }
                }]
            }),
            _ => serde_json::json!({"tables": []}),
        }
    }

    impl Agent {
        /// The public seal key the agent of `node` reports, the same one each time.
        pub fn seal_key(&self, node: &str) -> String {
            use sha2::Digest as _;
            orbit_proto::seal::SealKey::from_bytes(sha2::Sha256::digest(node).into()).public()
        }

        pub fn new(
            answer: impl Fn(&str, &Value) -> Result<Value, orbit_proto::ActionError>
            + Send
            + Sync
            + 'static,
        ) -> Arc<Self> {
            Self::new_with_node(move |_node, kind, params| answer(kind, params))
        }

        pub fn new_with_node(
            answer: impl Fn(&str, &str, &Value) -> Result<Value, orbit_proto::ActionError>
            + Send
            + Sync
            + 'static,
        ) -> Arc<Self> {
            Self::new_with_receipt(move |node, kind, params| match answer(node, kind, params) {
                Ok(output) => ActionResult::success(uuid::Uuid::nil(), output),
                Err(error) => ActionResult::failure(uuid::Uuid::nil(), error),
            })
        }

        /// Builds a fake agent returning full [`ActionResult`] receipts (including structured
        /// failure `output` payloads such as `ci.scaleset_run` verified-cleanup evidence).
        pub fn new_with_receipt(
            answer: impl Fn(&str, &str, &Value) -> ActionResult + Send + Sync + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                answer: Box::new(answer),
                waiters: Mutex::default(),
                hold: AtomicBool::new(false),
                hold_kinds: Mutex::default(),
                hold_nth_kinds: Mutex::default(),
                journal: Mutex::default(),
                wire: Mutex::default(),
                runs: Mutex::default(),
                resent: Mutex::default(),
                pending: Mutex::default(),
                receipt_held: Notify::new(),
                objects: Mutex::default(),
                object_store: Mutex::default(),
                call_no_responders: AtomicUsize::new(0),
            })
        }

        /// Makes the next `count` RPC calls return `CallError::NoResponders` before normal replies,
        /// simulating a brief `orbit-agent` restart/swap window.
        pub fn fail_next_calls_with_no_responders(&self, count: usize) {
            self.call_no_responders.store(count, Ordering::SeqCst);
        }

        pub(super) fn take_call_no_responders(&self) -> bool {
            self.call_no_responders
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        }

        /// Stores object `name` in `bucket` inside the fake agent's in-memory object store.
        pub fn put_object(&self, bucket: &str, name: &str, bytes: Vec<u8>) {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .insert((bucket.to_owned(), name.to_owned()), bytes);
        }

        /// Reads a clone of object `name` from `bucket` without removing it.
        pub fn get_object(&self, bucket: &str, name: &str) -> Option<Vec<u8>> {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .get(&(bucket.to_owned(), name.to_owned()))
                .cloned()
        }

        /// Removes and returns object `name` from `bucket`.
        pub fn take_object(&self, bucket: &str, name: &str) -> Option<Vec<u8>> {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .remove(&(bucket.to_owned(), name.to_owned()))
        }

        /// Deletes object `name` from `bucket` in the fake agent's in-memory object store.
        pub fn delete_object(&self, bucket: &str, name: &str) {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .remove(&(bucket.to_owned(), name.to_owned()));
        }

        /// Whether object `name` currently exists in `bucket`.
        pub fn has_object(&self, bucket: &str, name: &str) -> bool {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .contains_key(&(bucket.to_owned(), name.to_owned()))
        }

        /// Returns the number of objects currently stored across all buckets.
        pub fn stored_object_count(&self) -> usize {
            self.object_store
                .lock()
                .expect("fake agent lock poisoned")
                .len()
        }

        /// Records an object move between buckets in place of the object store.
        pub fn object_moved(&self, entry: String) {
            self.objects
                .lock()
                .expect("fake agent lock poisoned")
                .push(entry);
        }

        /// The object moves so far, as [`Self::object_moved`] recorded them.
        pub fn object_moves(&self) -> Vec<String> {
            self.objects
                .lock()
                .expect("fake agent lock poisoned")
                .clone()
        }

        pub(super) fn wait_for(&self, node: &str, order: &str) -> oneshot::Receiver<ActionResult> {
            let (answer, waits) = oneshot::channel();
            let node = node.to_owned();
            self.waiters
                .lock()
                .expect("fake agent lock poisoned")
                .insert(order.to_owned(), Waiter { node, answer });
            waits
        }

        pub(super) fn forget_waiter(&self, order: &str) -> bool {
            self.waiters
                .lock()
                .expect("fake agent lock poisoned")
                .remove(order)
                .is_some()
        }

        /// Answers whoever waits for `order` from `node`. Whether somebody did.
        pub(super) fn deliver(&self, node: &str, order: &str, result: ActionResult) -> bool {
            let mut waiters = self.waiters.lock().expect("fake agent lock poisoned");
            if waiters.get(order).is_none_or(|waiter| waiter.node != node) {
                return false;
            }
            waiters
                .remove(order)
                .is_some_and(|waiter| waiter.answer.send(result).is_ok())
        }

        /// Holds every receipt, or (false) none.
        pub fn hold(&self, hold: bool) {
            self.hold.store(hold, Ordering::SeqCst);
            if !hold {
                self.hold_kinds
                    .lock()
                    .expect("fake agent lock poisoned")
                    .clear();
                self.hold_nth_kinds
                    .lock()
                    .expect("fake agent lock poisoned")
                    .clear();
            }
        }

        /// Holds the receipts of orders of `kind`, until `hold(false)`.
        pub fn hold_kind(&self, kind: &str) {
            self.hold_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .push(kind.to_owned());
        }

        /// Holds the receipt of the `nth` (1-based) order of `kind`, until `hold(false)`.
        pub fn hold_nth_kind(&self, kind: &str, nth: usize) {
            self.hold_nth_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .insert(kind.to_owned(), nth);
        }

        /// Every order received, also those that came again.
        pub fn wire_orders(&self) -> Vec<WireOrder> {
            self.wire.lock().expect("fake agent lock poisoned").clone()
        }

        /// Every order carried out, once each.
        pub fn runs(&self) -> Vec<Run> {
            self.runs.lock().expect("fake agent lock poisoned").clone()
        }

        /// The orders that came again and were answered from the journal.
        pub fn resent(&self) -> Vec<String> {
            self.resent
                .lock()
                .expect("fake agent lock poisoned")
                .clone()
        }

        /// Restores an order the agent journaled before a test Hub process stopped.
        pub fn restore_receipt(&self, receipt: Receipt, kind: &str) {
            self.journal
                .lock()
                .expect("fake agent lock poisoned")
                .insert(receipt.order, (kind.into(), receipt.result));
        }

        /// Drains receipts held while [`hold`] was set.
        pub fn drain_pending(&self) -> Vec<(String, Receipt)> {
            std::mem::take(&mut *self.pending.lock().expect("fake agent lock poisoned"))
        }

        /// Removes and returns one held receipt matching `order_id`, leaving others held.
        pub fn take_pending(&self, order_id: &str) -> Option<(String, Receipt)> {
            let mut pending = self.pending.lock().expect("fake agent lock poisoned");
            let pos = pending.iter().position(|(_, r)| r.order == order_id)?;
            Some(pending.remove(pos))
        }

        /// Waits for the fake agent to hold a receipt before a test releases it.
        pub async fn wait_for_held_receipt(&self) {
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                self.receipt_held.notified(),
            )
            .await
            .expect("the fake agent received and held the order");
        }

        /// Number of receipts currently waiting to be released.
        pub fn pending_count(&self) -> usize {
            self.pending.lock().expect("fake agent lock poisoned").len()
        }

        /// What became of the order `id`: one whose answer is held still runs.
        fn outcome(&self, id: &str) -> rpc::OrderOutcomeReply {
            let pending = self.pending.lock().expect("fake agent lock poisoned");
            if pending.iter().any(|(_, receipt)| receipt.order == id) {
                return rpc::OrderOutcomeReply::Running;
            }
            let journal = self.journal.lock().expect("fake agent lock poisoned");
            journal
                .get(id)
                .map_or(rpc::OrderOutcomeReply::Unknown, |(_, result)| {
                    rpc::OrderOutcomeReply::Ended(result.clone())
                })
        }

        /// Answers one call as the agent's call server does: runs [`Answer`] on its kind
        /// and params. A call takes no journal and is never held.
        pub(super) fn call<C: orbit_proto::rpc::Call>(
            &self,
            node: &str,
            request: &orbit_proto::rpc::Request,
        ) -> Result<C::Reply, String> {
            let params = request.params.clone();
            // The journal knows this, whatever a test answers for its orders.
            if let Ok(rpc::OrderOutcome { id, .. }) = serde_json::from_value(params.clone())
                && request.kind == <rpc::OrderOutcome as rpc::Call>::KIND
            {
                let outcome = serde_json::to_value(self.outcome(&id)).expect("an outcome is JSON");
                return serde_json::from_value(outcome).map_err(|error| error.to_string());
            }
            if request.kind == <rpc::ConfirmRemoval as rpc::Call>::KIND {
                // A test's agent may never answer it.
                if let Err(error) = (self.answer)(node, &request.kind, &params).into_result() {
                    return Err(error.to_string());
                }
                let journal = self.journal.lock().expect("fake agent lock poisoned");
                let known = params["order"]
                    .as_str()
                    .is_some_and(|id| journal.contains_key(id));
                let answer = known
                    .then_some(Value::Null)
                    .ok_or("node.not_removed: no such removal")?;
                return serde_json::from_value(answer).map_err(|error| error.to_string());
            }
            let outcome = (self.answer)(node, &request.kind, &params).into_result();
            self.runs
                .lock()
                .expect("fake agent lock poisoned")
                .push(Run {
                    node: node.to_owned(),
                    order: String::new(),
                    kind: request.kind.clone(),
                    params,
                });
            // An answer written for orders (`{}`, `{"state": ...}`) is no reply; the call then gets an empty one.
            let output = outcome.map_err(|error| error.to_string())?;
            serde_json::from_value(output)
                .or_else(|_| serde_json::from_value(empty_reply(&request.kind)))
                .map_err(|err| format!("no empty reply to {}: {err}", request.kind))
        }

        /// Takes one order; answers its result unless the agent holds receipts.
        pub(super) fn take(&self, node: &str, order: &Order) -> Option<ActionResult> {
            self.wire
                .lock()
                .expect("fake agent lock poisoned")
                .push(WireOrder {
                    node: node.to_owned(),
                    order: order.clone(),
                });
            let expired_probe = chrono::Utc::now() > order.expires_at;
            let mut journal = self.journal.lock().expect("fake agent lock poisoned");
            let result = if let Some((kind, done)) = journal.get(&order.id) {
                self.resent
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push(order.id.clone());
                // As the agent: an id that ran as another kind is refused, never answered with that result.
                if *kind == order.kind {
                    done.clone()
                } else {
                    ActionResult::failure(
                        uuid::Uuid::nil(),
                        format!(
                            "order {} already ran as {kind}; refused as {}",
                            order.id, order.kind
                        ),
                    )
                }
            } else if expired_probe {
                ActionResult::failure(uuid::Uuid::nil(), "order expired before the node ran it")
            } else {
                let params = order.params.clone();
                let done = (self.answer)(node, &order.kind, &params);
                self.runs
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push(Run {
                        node: node.to_owned(),
                        order: order.id.clone(),
                        kind: order.kind.clone(),
                        params,
                    });
                journal.insert(order.id.clone(), (order.kind.clone(), done.clone()));
                done
            };
            let nth_held = self
                .hold_nth_kinds
                .lock()
                .expect("fake agent lock poisoned")
                .get(&order.kind)
                .is_some_and(|&nth| {
                    self.runs
                        .lock()
                        .expect("fake agent lock poisoned")
                        .iter()
                        .filter(|r| r.kind == order.kind)
                        .count()
                        >= nth
                });
            let held = !expired_probe
                && (self.hold.load(Ordering::SeqCst)
                    || self
                        .hold_kinds
                        .lock()
                        .expect("fake agent lock poisoned")
                        .contains(&order.kind)
                    || nth_held);
            if held {
                self.pending
                    .lock()
                    .expect("fake agent lock poisoned")
                    .push((
                        node.to_owned(),
                        Receipt {
                            order: order.id.clone(),
                            result,
                        },
                    ));
                self.receipt_held.notify_one();
                None
            } else {
                Some(result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call waits for a node that is away for a moment. Once the Hub stops, nobody is coming back: whoever waited for the
    /// whole budget then would hold up the stop as long.
    #[tokio::test(start_paused = true)]
    async fn a_call_of_a_hub_that_stops_ends_at_once() {
        let bus = Bus::new();
        let long = Duration::from_secs(60);
        let call = async || {
            let start = tokio::time::Instant::now();
            let call = rpc::RunningOrders {};
            let answer = bus.call_answer_retrying("beast", &call, long, NO_RESPONDERS_RETRY_BUDGET);
            (answer.await.map(drop), start.elapsed())
        };
        let (away, waited) = call().await;
        assert!(
            matches!(away, Err(rpc::CallError::NoResponders)),
            "{away:?}"
        );
        assert_eq!(waited, NO_RESPONDERS_RETRY_BUDGET);

        bus.close().await;
        let (stopped, waited) = call().await;
        assert!(
            matches!(stopped, Err(rpc::CallError::Failed(_))),
            "{stopped:?}"
        );
        assert_eq!(waited, Duration::ZERO);
        // The answer to an order may still come: the next Hub asks for it.
        let ended = bus.ask("node.beast.order", Bytes::new(), long).await;
        assert!(comes_back(&ended.unwrap_err()));
    }
}
