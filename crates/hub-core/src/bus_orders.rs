//! The orders the Hub gives a node on the message bus, signed ([`orbit_bus_proto::order`]), beside the sealed ones on NATS
//! ([`crate::bus`]) while the fleet moves. Which of the two an order takes is saved before it is sent
//! ([`crate::db::order_transports`]), and nothing here ever turns to NATS.
//!
//! An order ([`send`]) is a call that stays open until its action ended. The Hub calls again with the same order until it has
//! the answer or the order's time is over: after a lost connection, a restart of the node's agent or its own, and before a call
//! gets too old ([`Calls`]). The node's journal answers what ran already, and an order that still runs is joined, so nothing
//! runs twice.
//!
//! The records know each order that may still run ([`db::order_transports::unfinished`]), whether or not somebody waits for it.
//! [`settle`] asks the nodes about those that nobody waits for any more.
//!
//! A `node.remove` that worked ends the agent, and its journal goes with it. So the node first stores the result here
//! ([`answer_nodes`]), and ends only once the Hub said that it has it. From then on the records answer for that order, whether or not
//! the node can ([`Stored`]).
//!
//! Orders can hold passwords. Nothing here logs one, or puts one into an error. An error repeats the code with which a node
//! refused, and what a failed action said only for an order that held no secret ([`secrets`]).

use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use orbit_bus_client::Error;
use orbit_bus_proto::{code, fleet, order};
use orbit_proto::{
    ActionError, ActionResult, Receipt, action, ask, is_action_code, is_order_id, rpc,
};
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;
use zeroize::{Zeroize as _, Zeroizing};

use crate::asks::{self, Failure, Refusal};
use crate::bus::jittered_backoff;
use crate::bus_link::{Link, Waits};
use crate::node_id::NodeId;
use crate::operations::{JobError, db_err};
use crate::presence::Transport;
use crate::{AppState, db};

mod secrets;

pub(crate) use secrets::holds_secrets;
use secrets::{code_of, withhold};

/// The first and the longest pause before the bus is asked again. Tests give a node seconds to come to the bus instead of minutes,
/// so the longest is as much shorter there: a node that comes in time is asked in time.
const RETRY: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_millis(if cfg!(any(test, feature = "test-fixtures")) {
    500
} else {
    5000
});
/// How long the Hub asks once what became of an order.
const OUTCOME_WAIT: Duration = Duration::from_secs(30);
/// How long after an order's time a node may still take it, as the two clocks may differ.
const SKEW: i64 = 60;
/// How soon [`settle`] looks again for orders of which nobody could say what became of them.
const SETTLE_AGAIN: Duration = Duration::from_secs(30);
/// How long it leaves the records alone in between, whatever happens.
const SETTLE_PAUSE: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// How long the answer to an order may still take once its receipt is stored. It comes after the node heard that, so then the node
/// does not need its credentials any more, which whoever waits for the order may take away.
const PARTING: Duration = Duration::from_secs(2);
/// The Hub is not connected to the bus.
const AWAY: &str = "bus.unavailable";

/// An order for one node, signed. Its parameters are in it in the clear, so it goes nowhere but into a call on the bus.
pub struct Signed {
    pub id: String,
    pub kind: String,
    /// The node's identity.
    pub node: String,
    /// Wiped when they are dropped.
    bytes: Bytes,
}

/// Whoever is about to send an order, from before the records say that it may run: so nobody else asks about it meanwhile, and no
/// receipt is missed that is stored from then on.
pub(crate) struct Waiting<'a> {
    waits: Waits<'a>,
    /// Counts the receipts that were stored.
    receipts: watch::Receiver<u64>,
    /// The count before the records were read.
    count: u64,
}

impl<'a> Waiting<'a> {
    pub(crate) fn begin(link: &'a Link, id: &str, node: &str) -> Self {
        let (waits, receipts) = (link.wait_for(id, node), link.receipts());
        let count = *receipts.borrow();
        Self {
            waits,
            receipts,
            count,
        }
    }

    /// Nothing goes out over the bus.
    pub(crate) fn dismiss(self) {
        self.waits.dismiss();
    }

    /// The signed `order` may go out: the records count it as unfinished, and had no receipt of it. `secrets`: it may hold one now, or
    /// did when it was sent before ([`db::order_transports::PinAndBegin::secrets`]).
    pub(crate) fn sends(self, order: Signed, secrets: bool) -> Ready<'a> {
        Ready {
            order,
            secrets,
            waiting: self,
        }
    }
}

/// An order that the records count as unfinished, ready to be sent ([`send`]).
pub(crate) struct Ready<'a> {
    pub(crate) order: Signed,
    secrets: bool,
    waiting: Waiting<'a>,
}

impl std::fmt::Debug for Ready<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.order.fmt(f)
    }
}

/// `receipt` of the order `id` of `kind`, as [`send`] returns it. `secrets` as in [`Waiting::sends`].
pub(crate) fn answered(
    node: &str,
    id: &str,
    kind: &str,
    secrets: bool,
    mut receipt: ActionResult,
) -> ActionResult {
    if secrets {
        withhold(node, id, kind, &mut receipt);
    }
    receipt
}

/// How long one call for an order may stay open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Calls {
    pub longest: Duration,
    /// When the Hub calls again for an order that takes longer than that. It leaves the call before, which cancels nothing, and
    /// the node joins the new one to the action. So much later the old one would have ended the action.
    pub renew: Duration,
}

impl Calls {
    pub const ORDER: Self = Self {
        longest: Duration::from_hours(2),
        renew: Duration::from_hours(1),
    };

    /// The limit of the next call for an order with `left` to go, and after how long the Hub renews it, if it has to.
    fn next(self, left: Duration) -> (Duration, Option<Duration>) {
        if left > self.longest {
            (self.longest, Some(self.renew))
        } else {
            (left, None)
        }
    }
}

impl std::fmt::Debug for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signed")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// The subject of `what` for the node called `node`, which is its identity on the bus.
async fn subject(node: &str, what: &str) -> db::Result<String> {
    let id = db::node_ids::require(node).await?;
    Ok(fleet::to_node(&id.to_string(), what))
}

/// Signs the order `id` for `node`.
///
/// # Errors
/// `order.invalid` for an id no node takes, `order.too_large`, or the signing key cannot be read.
pub async fn sign(
    node: NodeId,
    id: String,
    kind: &str,
    params: &Value,
    expires_at: DateTime<Utc>,
) -> Result<Signed, JobError> {
    if !is_order_id(&id) {
        return Err(JobError::coded(
            "order.invalid",
            "the order's id is malformed",
        ));
    }
    let key = db::hub_key::signing_key().await.map_err(db_err)?;
    let params = serde_json::to_vec(params)
        .map_err(|_| JobError::coded("order.invalid", "the parameters are no JSON"))?;
    let mut order = order::Order {
        order_id: id,
        kind: kind.to_owned(),
        node: node.to_string(),
        expires_at: expires_at.timestamp(),
        params,
    };
    let signed = order.sign(&key).map(Zeroizing::new);
    order.params.zeroize();
    let signed = signed.map_err(|_| {
        JobError::coded(
            "order.too_large",
            format_args!("the {kind} order does not fit one message of the bus"),
        )
    })?;
    Ok(Signed {
        id: order.order_id,
        kind: order.kind,
        node: order.node,
        bytes: Bytes::from_owner(signed),
    })
}

/// Refuses an order that may take longer than a node lets one expire ahead.
///
/// # Errors
/// `operation.too_long`.
pub fn fits(timeout: Duration) -> Result<(), JobError> {
    if i64::try_from(timeout.as_secs()).is_ok_and(|seconds| seconds < order::LONGEST) {
        return Ok(());
    }
    Err(JobError::coded(
        "operation.too_long",
        format_args!(
            "the order may take {}s, longer than a node takes orders for",
            timeout.as_secs()
        ),
    ))
}

/// What went wrong, without anything the other end said.
pub(crate) fn reason(error: &Error) -> &str {
    match error {
        Error::Refused(refusal) if is_action_code(&refusal.code) => &refusal.code,
        // The other end can say anything.
        Error::Refused(_) => "bus.refused",
        Error::Lost(_) => AWAY,
        Error::Frame(_) => "bus.protocol",
    }
}

/// Whether the answer may still come: the node, the bus or the connection is away, or the node could not write its journal.
/// Everything else is an answer.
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
                | code::HUB_SUPERSEDED
                | code::QUOTA
                | orbit_proto::ORDER_UNAVAILABLE
        ),
    }
}

fn unanswered(node: &str, wait: Duration, why: &str) -> ActionError {
    ActionError::coded(
        "operation.timed_out",
        format_args!(
            "node {node} did not answer on the message bus within {}s ({why})",
            wait.as_secs()
        ),
    )
}

/// Takes the receipts of the nodes' orders from now on ([`ask::RECEIPT`]). The node hears that one is stored only after it is, and
/// whoever waits for it does so too.
///
/// A receipt that is not for an order of the node that ends its agent is refused like one of an order that nobody knows. So is the
/// first one that comes after its removal failed: the node is one of the fleet again, and must stay.
pub fn answer_nodes(state: &AppState) {
    let link = Arc::clone(&state.bus_link);
    state.asks.on(ask::RECEIPT, move |node, payload: Bytes| {
        let link = Arc::clone(&link);
        async move {
            let Receipt { order, result } = asks::read(&payload)?;
            if !is_order_id(&order) {
                let refusal = Refusal::new(ask::INVALID, "the order's id is malformed");
                return Err(Failure::from(refusal));
            }
            // The node may leave at any moment. What was stored by then must still wake whoever waits for it.
            let stores = laravel::task::spawn(async move {
                let kind = action::NODE_REMOVE;
                let stored = result.ok
                    && db::order_transports::store_receipt(&order, &node, kind, &result).await?;
                if stored {
                    link.receipt_stored();
                }
                Ok::<_, laravel::Error>(stored)
            });
            let ended = |_| Failure::Failed("storing a receipt did not end".into());
            if stores.await.map_err(ended)?? {
                return Ok(());
            }
            Err(Refusal::new(ask::DENIED, "the node has no order for such a receipt").into())
        }
    });
}

/// The receipt that `node` stored of the order `id`, if it does.
struct Stored<'a> {
    id: &'a str,
    node: &'a str,
    /// Counts the receipts that were stored. It is there before the records are read, so none is missed.
    news: watch::Receiver<u64>,
    /// The count when the records were last read, and had none for this order.
    read: Option<u64>,
}

impl<'a> Stored<'a> {
    fn of(link: &Link, id: &'a str, node: &'a str) -> Self {
        Self {
            id,
            node,
            news: link.receipts(),
            read: None,
        }
    }

    /// As the records were when `ready` was made so: without a receipt.
    fn since(ready: &'a Ready<'_>, node: &'a str) -> Self {
        Self {
            id: &ready.order.id,
            node,
            news: ready.waiting.receipts.clone(),
            read: Some(ready.waiting.count),
        }
    }

    /// The receipt, if it is stored by now. Reads the records only when they may have got one since the last time.
    async fn now(&mut self) -> Option<ActionResult> {
        let count = *self.news.borrow_and_update();
        if self.read == Some(count) {
            return None;
        }
        match db::order_transports::receipt(self.id, self.node).await {
            Ok(None) => self.read = Some(count),
            Ok(receipt) => return receipt,
            Err(error) => {
                tracing::warn!(order = %self.id, node = %self.node, %error, "cannot read whether an order has a receipt");
                self.read = None;
            }
        }
        None
    }

    /// The receipt, once one is stored.
    async fn comes(&mut self) -> ActionResult {
        loop {
            if let Some(result) = self.now().await {
                return result;
            }
            if self.read.is_some() {
                // The link has the other end, and outlives this.
                let _ = self.news.changed().await;
            } else {
                tokio::time::sleep(RETRY).await;
            }
        }
    }

    /// What `work` comes to, unless the receipt is stored before or meanwhile.
    async fn or<T>(&mut self, work: impl Future<Output = T>) -> ControlFlow<ActionResult, T> {
        if let Some(result) = self.now().await {
            return ControlFlow::Break(result);
        }
        tokio::select! {
            biased;
            result = self.comes() => ControlFlow::Break(result),
            done = work => ControlFlow::Continue(done),
        }
    }
}

/// A pause that doubles each time.
struct Pause(Duration);

impl Pause {
    const fn new() -> Self {
        Self(RETRY)
    }

    async fn wait(&mut self, left: Duration) {
        tokio::time::sleep(jittered_backoff(self.0).min(left)).await;
        self.0 = (self.0 * 2).min(RETRY_MAX);
    }
}

/// Sends the order `ready` to `node` and waits up to `wait` for its result. While somebody else holds `resend`, the order is not sent
/// again: a cancellation that has no answer yet must not start what it is to stop. An order that gets its receipt before is not sent
/// at all.
///
/// # Errors
/// `operation.timed_out` when no answer came, also because the bus or the node was away the whole time, or the code with which
/// the node refused the order.
pub(crate) async fn send(
    link: &Link,
    node: &str,
    ready: &Ready<'_>,
    wait: Duration,
    resend: &Mutex<()>,
) -> Result<ActionResult, ActionError> {
    let order = &ready.order;
    let result = match deliver(link, node, ready, wait, resend).await {
        Ok(result) => {
            ended(&order.id, node, None).await;
            result
        }
        // The caller gives the node up now, or takes it back. A receipt that was stored meanwhile still counts, and none does later.
        Err(error) if order.kind == action::NODE_REMOVE => {
            match db::order_transports::close(&order.id, node).await {
                Ok(Some(result)) => result,
                Ok(None) => return Err(error),
                Err(closing) => {
                    tracing::warn!(order = %order.id, %node, error = %closing, "cannot note that an order was given up");
                    return Err(error);
                }
            }
        }
        Err(error) => return Err(error),
    };
    Ok(answered(
        node,
        &order.id,
        &order.kind,
        ready.secrets,
        result,
    ))
}

/// The records may keep an order that ended: [`settle`] asks for it then.
async fn ended(id: &str, node: &str, until: Option<i64>) {
    if let Err(error) = db::order_transports::ended(id, node, until).await {
        tracing::warn!(order = %id, %node, %error, "cannot note that an order ended");
    }
}

/// [`ended`], as `node` itself said of an order of `kind`. A `node.remove` ends with its receipt: the node still has to store that after
/// it `worked`, or may have to, and whoever sent the order waits for it.
async fn ended_there(id: &str, node: &str, kind: &str, worked: bool) {
    if !(worked && kind == action::NODE_REMOVE) {
        ended(id, node, None).await;
    }
}

async fn deliver(
    link: &Link,
    node: &str,
    ready: &Ready<'_>,
    wait: Duration,
    resend: &Mutex<()>,
) -> Result<ActionResult, ActionError> {
    let order = &ready.order;
    let mut stored = Stored::since(ready, node);
    let subject = fleet::to_node(&order.node, fleet::ORDER);
    let deadline = Instant::now() + wait;
    let mut pause = Pause::new();
    let mut why = AWAY.to_owned();
    loop {
        let turn = async { drop(tokio::time::timeout_at(deadline, resend.lock()).await) };
        if let ControlFlow::Break(result) = stored.or(turn).await {
            return Ok(result);
        }
        let started = Instant::now();
        let left = deadline.saturating_duration_since(started);
        if left.is_zero() {
            return Err(unanswered(node, wait, &why));
        }
        let (limit, renew) = link.calls().next(left);
        let mut call = std::pin::pin!(link.call(&subject, order.bytes.clone(), limit));
        let renewal = async {
            match renew {
                Some(renew) => tokio::time::sleep(renew).await,
                None => std::future::pending().await,
            }
        };
        let answer = tokio::select! {
            biased;
            answer = &mut call => answer,
            result = stored.comes() => {
                // The node may not know yet that it is stored. Its answer says that it does. An end of the call says that no answer
                // comes.
                let _ = tokio::time::timeout(PARTING, call).await;
                return Ok(result);
            }
            () = renewal => continue,
        };
        if answer.is_err()
            && let Some(result) = stored.now().await
        {
            return Ok(result);
        }
        match answer {
            Ok(answer) => {
                return serde_json::from_slice(&answer).map_err(|_| {
                    ActionError::coded(
                        "order.answer_invalid",
                        format_args!("node {node} answered order {} with no result", order.id),
                    )
                });
            }
            Err(error) if comes_back(&error) => {
                reason(&error).clone_into(&mut why);
                tracing::debug!(%why, %node, order = %order.id, "the order has no answer yet; calling again");
                // A call that was open for a while was no failure to reach the node.
                if started.elapsed() > RETRY_MAX {
                    pause = Pause::new();
                }
                if let ControlFlow::Break(result) = stored.or(pause.wait(left)).await {
                    return Ok(result);
                }
            }
            Err(error) if error.code() == Some(code::TIMEOUT) => {
                return Err(unanswered(node, wait, code::TIMEOUT));
            }
            Err(error) => {
                let why = reason(&error);
                return Err(ActionError::coded(
                    why,
                    format_args!("node {node} did not take order {} ({why})", order.id),
                ));
            }
        }
    }
}

/// Asks `node` one call about its orders, each time for up to `wait`, and again for `retry` while nobody answers. So only for
/// a call that may arrive twice.
///
/// # Errors
/// The node's own error, or why nobody answered.
pub async fn call<C: rpc::Call>(
    link: &Link,
    node: &str,
    call: &C,
    wait: Duration,
    retry: Duration,
) -> Result<C::Reply, String> {
    let malformed = |what: &str| format!("the {what} {} is malformed", C::KIND);
    let payload = rpc::Request::new(call).and_then(|request| request.encode());
    let payload = Bytes::from_owner(payload.map_err(|_| malformed("call"))?);
    let subject = subject(node, fleet::RPC).await.map_err(db_err)?;
    let give_up = Instant::now() + retry;
    let mut pause = Pause::new();
    loop {
        let error = match link.call(&subject, payload.clone(), wait).await {
            Ok(answer) => {
                return serde_json::from_slice::<rpc::Answer<C::Reply>>(&answer)
                    .map_err(|_| malformed("answer to"))?
                    .into_result()
                    .map_err(|error| {
                        // Its own words may be about the order.
                        let code = code_of(&error);
                        format!("node {node} refused {} ({code})", C::KIND)
                    });
            }
            Err(error) => error,
        };
        let left = give_up.saturating_duration_since(Instant::now());
        let again = comes_back(&error) || error.code() == Some(code::TIMEOUT);
        if !again || left.is_zero() {
            return Err(format!(
                "node {node} did not answer {} on the message bus ({})",
                C::KIND,
                reason(&error)
            ));
        }
        pause.wait(left).await;
    }
}

/// Tells `node` to cancel `order`, as [`call`] does. One with a receipt is finished, whoever is still there to say so.
///
/// # Errors
/// As [`call`].
pub async fn cancel(
    link: &Link,
    node: &str,
    order: &rpc::CancelOrder,
    wait: Duration,
    retry: Duration,
) -> Result<rpc::CancelOrderReply, String> {
    let asked = call(link, node, order, wait, retry);
    let reply = match Stored::of(link, &order.id, node).or(asked).await {
        ControlFlow::Break(_) => return Ok(rpc::CancelOrderReply::Finished),
        ControlFlow::Continue(reply) => reply?,
    };
    match reply {
        rpc::CancelOrderReply::Fenced => ended(&order.id, node, None).await,
        // It does not say how.
        rpc::CancelOrderReply::Finished => ended_there(&order.id, node, &order.kind, true).await,
        rpc::CancelOrderReply::Signaled | rpc::CancelOrderReply::Recovering => {}
    }
    Ok(reply)
}

/// What became of an order that was to be cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// It never begins, or its action stopped for the cancellation.
    Cancelled,
    /// It ended with another result, which the node keeps for the order when it comes again.
    Ended,
    /// The agent restarted during the action. Only the order itself settles it.
    Interrupted,
}

/// Cancels the order that the Hub sent `node` before its restart, and waits until the action ended. Sends no order, so nothing
/// starts. Each question is asked again until `give_up` while nobody answers.
///
/// # Errors
/// As [`call`]. Nobody knows then whether the action still runs.
pub async fn stop(
    link: &Link,
    node: &str,
    order: &rpc::CancelOrder,
    wait: Duration,
    give_up: Instant,
) -> Result<Stopped, String> {
    let left = || give_up.saturating_duration_since(Instant::now());
    match cancel(link, node, order, wait, left()).await? {
        rpc::CancelOrderReply::Fenced => return Ok(Stopped::Cancelled),
        rpc::CancelOrderReply::Recovering => return Ok(Stopped::Interrupted),
        rpc::CancelOrderReply::Signaled | rpc::CancelOrderReply::Finished => {}
    }
    let outcome = rpc::OrderOutcome {
        id: order.id.clone(),
        wait_seconds: OUTCOME_WAIT.as_secs() - 5,
    };
    let mut stored = Stored::of(link, &order.id, node);
    loop {
        let asked = call(link, node, &outcome, OUTCOME_WAIT, left());
        let reply = match stored.or(asked).await {
            // Only an order that worked has one.
            ControlFlow::Break(_) => return Ok(Stopped::Ended),
            ControlFlow::Continue(reply) => reply?,
        };
        match reply {
            rpc::OrderOutcomeReply::Ended(result) => {
                ended_there(&order.id, node, &order.kind, result.ok).await;
                return Ok(match result.error_code.as_deref() {
                    Some(rpc::CANCELLED) => Stopped::Cancelled,
                    _ => Stopped::Ended,
                });
            }
            rpc::OrderOutcomeReply::Running => tokio::time::sleep(RETRY).await,
            rpc::OrderOutcomeReply::Interrupted | rpc::OrderOutcomeReply::Unknown => {
                return Ok(Stopped::Interrupted);
            }
        }
    }
}

/// The result of the order `id` from its receipt, or else from the journal of `node`; none when it has none. A failure is
/// kept as [`send`] keeps it.
///
/// # Errors
/// As [`call`].
pub async fn recall(
    link: &Link,
    node: &str,
    id: &str,
    wait: Duration,
    retry: Duration,
) -> Result<Option<ActionResult>, String> {
    let outcome = rpc::OrderOutcome {
        id: id.to_owned(),
        // The answer needs a moment to arrive.
        wait_seconds: wait.as_secs().saturating_sub(5),
    };
    let asked = call(link, node, &outcome, wait, retry);
    let (mut result, stored) = match Stored::of(link, id, node).or(asked).await {
        ControlFlow::Break(result) => (result, true),
        ControlFlow::Continue(reply) => {
            let rpc::OrderOutcomeReply::Ended(result) = reply? else {
                return Ok(None);
            };
            (result, false)
        }
    };
    // Records that cannot be read say nothing about it.
    let sent = db::order_transports::sent(id, node)
        .await
        .unwrap_or_default();
    let kind = sent.kind.as_deref().unwrap_or_default();
    if !stored {
        ended_there(id, node, kind, result.ok).await;
    }
    if !sent.plain {
        withhold(node, id, kind, &mut result);
    }
    Ok(Some(result))
}

/// Waits up to `wait` for the result of the order `id`, which `node` got earlier. Sends no order, so nothing starts.
///
/// # Errors
/// `operation.timed_out`.
pub async fn wait_receipt(
    link: &Link,
    node: &str,
    id: &str,
    wait: Duration,
) -> Result<ActionResult, ActionError> {
    let deadline = Instant::now() + wait;
    let mut pause = Pause::new();
    let mut receipts = link.receipts();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(unanswered(node, wait, "no result"));
        }
        let limit = left.min(OUTCOME_WAIT);
        if let Ok(Some(result)) = recall(link, node, id, limit, Duration::ZERO).await {
            return Ok(result);
        }
        tokio::select! {
            () = pause.wait(left) => {}
            _ = receipts.changed() => {}
        }
    }
}

/// What [`settle`] learned of an order.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Settled {
    Ended,
    Runs,
    Unknown,
}

/// Finds out what became of the orders that nobody waits for any more, as after a restart of the Hub or a job that gave up. Until
/// their node says that they ended, or its receipt did, the records count them as unfinished. Never ends.
pub async fn settle(state: &AppState) {
    let link = &state.bus_link;
    let mut changes = state.presence.changes();
    loop {
        changes.borrow_and_update();
        if let Err(error) = db::order_transports::settle_receipts().await {
            tracing::warn!(%error, "cannot note that the orders with a receipt ended");
        }
        let (unfinished, failed) = match db::order_transports::unfinished(Utc::now()).await {
            Ok(orders) => (orders, false),
            Err(error) => {
                tracing::warn!(%error, "cannot read which orders are unfinished");
                (Vec::new(), true)
            }
        };
        // Whoever waits for one learns it first, and a node that is away tells nothing.
        let asked = unfinished.iter().filter(|order| {
            !link.waits(&order.id, &order.node)
                && state.presence.transport(&order.node) == Some(Transport::Bus)
        });
        let settled = futures::future::join_all(asked.map(|order| ask(link, order))).await;
        tokio::time::sleep(SETTLE_PAUSE).await;
        if settled.contains(&Settled::Runs) {
            // It answers once one of them ends, or after a while.
            continue;
        }
        let again = failed || settled.contains(&Settled::Unknown);
        tokio::select! {
            () = link.abandoned() => {}
            _ = changes.changed() => {}
            () = tokio::time::sleep(SETTLE_AGAIN), if again => {}
        }
    }
}

async fn ask(link: &Link, order: &db::order_transports::Unfinished) -> Settled {
    let outcome = rpc::OrderOutcome {
        id: order.id.clone(),
        wait_seconds: OUTCOME_WAIT.as_secs() - 5,
    };
    let asked = call(link, &order.node, &outcome, OUTCOME_WAIT, Duration::ZERO);
    let ControlFlow::Continue(outcome) = Stored::of(link, &order.id, &order.node).or(asked).await
    else {
        // The records know that already.
        return Settled::Ended;
    };
    let over = match outcome {
        Ok(rpc::OrderOutcomeReply::Running) => return Settled::Runs,
        // The agent restarted during the action, so nothing of it runs. Only its own job sends it again.
        Ok(rpc::OrderOutcomeReply::Ended(_) | rpc::OrderOutcomeReply::Interrupted) => true,
        // It may be on its way as long as the node would take it.
        Ok(rpc::OrderOutcomeReply::Unknown) => Utc::now().timestamp() > order.until + SKEW,
        Err(error) => {
            tracing::debug!(%error, order = %order.id, "nobody says what became of an order");
            false
        }
    };
    if !over || link.waits(&order.id, &order.node) {
        return Settled::Unknown;
    }
    ended(&order.id, &order.node, Some(order.until)).await;
    Settled::Ended
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use ed25519_dalek::SigningKey;
    use orbit_bus_proto::MAX_PAYLOAD;
    use orbit_bus_proto::directory::PublicKey;
    use serde_json::json;

    use super::*;

    const SECRET: &str = "synthetic-hunter2";

    async fn pinned() -> PublicKey {
        let key = db::hub_key::public_key().await.unwrap();
        orbit_proto::bulk::parse_hub_key(&key).unwrap()
    }

    /// A node checks an order with the very key it pins at its enrollment, for as long as the longest orders take.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_takes_only_what_the_hub_signed_for_it_and_only_in_time(
        _app: laravel::Application,
    ) {
        let (now, params) = (Utc::now(), json!({"password": SECRET}));
        let expires_at = now + TimeDelta::hours(2);
        let (id, other) = (NodeId::new(), NodeId::new().to_string());
        let studio = &*id.to_string();
        let signed = sign(
            id,
            "op.database-write.0".into(),
            "database.write",
            &params,
            expires_at,
        );
        let signed = signed.await.unwrap();
        let key = pinned().await;
        let read = order::Order::verify(&signed.bytes, &key, studio, now.timestamp()).unwrap();
        assert_eq!(
            (&*read.order_id, &*read.kind, &*read.node),
            ("op.database-write.0", "database.write", studio)
        );
        assert_eq!(read.expires_at, expires_at.timestamp());
        assert_eq!(
            serde_json::from_slice::<Value>(&read.params).unwrap(),
            params
        );

        let refused = |bytes: &[u8], key: &PublicKey, node: &str, at: DateTime<Utc>| {
            let refusal = order::Order::verify(bytes, key, node, at.timestamp()).unwrap_err();
            assert!(!format!("{refusal} {refusal:?}").contains(SECRET));
            refusal.code
        };
        let just_before = expires_at - TimeDelta::seconds(1);
        assert!(order::Order::verify(&signed.bytes, &key, studio, just_before.timestamp()).is_ok());
        assert_eq!(
            refused(&signed.bytes, &key, studio, expires_at),
            code::ORDER_EXPIRED
        );
        assert_eq!(
            refused(&signed.bytes, &key, &other, now),
            code::ORDER_WRONG_NODE
        );
        let stranger = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        assert_eq!(
            refused(&signed.bytes, &stranger, studio, now),
            code::ORDER_INVALID
        );
        let mut altered = signed.bytes.to_vec();
        let at = altered
            .windows(SECRET.len())
            .position(|part| part == SECRET.as_bytes())
            .unwrap();
        altered[at] ^= 1;
        assert_eq!(refused(&altered, &key, studio, now), code::ORDER_INVALID);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_that_cannot_be_signed_does_not_show_its_parameters(
        _app: laravel::Application,
    ) {
        let expires_at = Utc::now() + TimeDelta::minutes(5);
        let params = json!({"password": SECRET});
        let shown = sign(
            NodeId::new(),
            "op.ping.0".into(),
            "ping",
            &params,
            expires_at,
        )
        .await;
        assert!(!format!("{:?}", shown.unwrap()).contains(SECRET));
        let bad = sign(NodeId::new(), "../x".into(), "ping", &params, expires_at).await;
        assert_eq!(bad.unwrap_err().code(), "order.invalid");
        let large = json!({"password": SECRET.repeat(MAX_PAYLOAD / SECRET.len())});
        let error = sign(
            NodeId::new(),
            "op.ping.1".into(),
            "ping",
            &large,
            expires_at,
        )
        .await;
        let error = error.unwrap_err();
        assert_eq!(error.code(), "order.too_large");
        assert!(!error.message().contains(SECRET));
    }

    /// Two hours are one call. What takes longer is more than one, each for at most two hours, and none of them is left until its
    /// limit: that would cancel the action.
    #[test]
    fn no_call_for_an_order_stays_open_for_more_than_two_hours() {
        use orbit_proto::action;
        let hours = Duration::from_hours;
        assert_eq!(Calls::ORDER.next(hours(2)), (hours(2), None));
        let seeded = json!({"seed_archive": {"key": "k"}});
        let create = crate::operations::order_timeout(action::INSTANCE_CREATE, &seeded);
        assert_eq!(create, Duration::from_mins(210));
        for budget in [create, Duration::from_secs(7201), hours(23)] {
            let (mut left, mut calls) = (budget, 0);
            loop {
                let (limit, renew) = Calls::ORDER.next(left);
                assert!(limit <= hours(2) && limit <= left);
                calls += 1;
                let Some(renew) = renew else {
                    assert_eq!(limit, left, "the last one has all the time that is left");
                    break;
                };
                assert!(renew + Duration::from_mins(30) < limit);
                left -= renew;
            }
            assert!(calls > 1, "{budget:?}");
        }
    }

    /// A node's refusal may say anything. Only its code goes on.
    #[test]
    fn a_refusal_is_known_by_its_code_alone() {
        let refusal = orbit_bus_proto::Refusal::new(code::ORDER_INVALID, SECRET);
        assert_eq!(reason(&refusal.into()), code::ORDER_INVALID);
        let refusal = orbit_bus_proto::Refusal::new("synthetic.hunter", "no");
        assert_eq!(reason(&refusal.into()), "bus.refused");
        assert_eq!(reason(&Error::Lost(SECRET.into())), AWAY);
    }

    /// The records were read as the order began. They are read again only once a receipt was stored since, and none is missed.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_receipt_between_the_beginning_and_the_sending_of_an_order_counts(
        _app: laravel::Application,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const REMOVE: &str = action::NODE_REMOVE;
        db::insert_node("n1", "n1", &[], Utc::now()).await.unwrap();
        let node = db::node_ids::require("n1").await.unwrap();
        let (link, id) = (Link::default(), format!("removal-{}", uuid::Uuid::new_v4()));
        let expires_at = Utc::now() + TimeDelta::minutes(5);
        let waiting = Waiting::begin(&link, &id, "n1");
        let bus = Some(Transport::Bus);
        let begun =
            db::order_transports::pin_and_begin(&id, node, "n1", bus, REMOVE, expires_at, false);
        assert_eq!(begun.await.unwrap().receipt, None);
        let signed = sign(node, id.clone(), REMOVE, &json!({}), expires_at).await;
        let ready = waiting.sends(signed.unwrap(), false);

        let reads = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&reads);
        laravel::db::listen(move |query| {
            if query.sql.starts_with("SELECT receipt") {
                seen.fetch_add(1, Ordering::SeqCst);
            }
        });
        let mut stored = Stored::since(&ready, "n1");
        for _ in 0..2 {
            assert_eq!(stored.now().await, None);
        }
        assert_eq!(reads.load(Ordering::SeqCst), 0, "nothing was stored since");

        let result = ActionResult::success(uuid::Uuid::nil(), json!({"unit": "orbit-agent"}));
        let taken = db::order_transports::store_receipt(&id, "n1", REMOVE, &result).await;
        assert!(taken.unwrap());
        link.receipt_stored();
        assert_eq!(stored.now().await.as_ref(), Some(&result));
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        // The Hub is on no bus, so only the records can answer.
        let (wait, resend) = (Duration::from_secs(60), Mutex::new(()));
        let sent = send(&link, "n1", &ready, wait, &resend);
        let sent = tokio::time::timeout(Duration::from_secs(5), sent).await;
        assert_eq!(sent.expect("it is there").unwrap(), result);
        assert_eq!(reads.load(Ordering::SeqCst), 2);
    }
}
