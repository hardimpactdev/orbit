//! The agent on NATS JetStream (Orbit's ADR 0271, without signed orders or the receipt plan): it
//! pulls this node's orders from its durable consumer, runs each whole action, publishes the
//! receipt and acknowledges the order only after JetStream stored the receipt. An order that is
//! never acknowledged comes back after the consumer's acknowledgement wait, and the journal answers
//! it. A `database.write` the journal saw start but not end is never run again: it fails as
//! `database.write_outcome_unknown` ([`crate::journal::at_most_once`]). While an action runs the
//! agent sends progress acknowledgements, so a long step is never sent again while it still runs. An order that arrives again while the agent still runs it (the
//! Hub resent it after a restart) is left for the run in progress, which sends the receipt. An
//! order to a node that is down waits in the stream until its agent pulls it, unless it expired
//! first. Each phase of a whole action goes out as progress on `<prefix>.agent.<node>.progress`.
//!
//! The agent Tool's swap restarts this agent. The order that prepared it closes the agent to new
//! orders before it leaves the running set, so the pull loop fetches no further order. Its receipt
//! is stored and its order acknowledged first; then the agent waits until the orders in flight
//! ended and the background host changes ([`Running::hold`]) settled ([`Running::drain`]), and only
//! then starts the swap. A swap that does not start opens the agent to orders again.
//!
//! A development replica relay ([`Running::hold_relay`]) outlives the Offer order that opened it:
//! its destination streams the snapshot after the order ended. The swap never cuts one off. A relay
//! that already lives when the swap is requested refuses it at once, before the drain, so the
//! refusal never waits behind a long order and reaches the Hub within its swap wait. Once the
//! orders drained, the decision to start is taken again under the same lock that admits relays, so
//! a relay a running Offer opened during the drain refuses it too. A refusal is
//! `tool.agent_update_busy`: the plan is dropped, the agent takes orders again, and a later update
//! finishes once no transfer needs this node.
//!
//! Each order runs on its own task, at most [`crate::orders::ORDER_SLOTS`] at once, so a long order (a database import of up to an hour)
//! holds one slot and never holds up the others. The consumer lets [`orbit_proto::stream::ORDER_ACK_PENDING`] orders wait for their
//! acknowledgement, well above the slots.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orbit_agent::Uplink;
use orbit_agent_tools::agent_install;
use orbit_incus::OutputCancel;
use orbit_proto::jetstream::with_progress_ack;
use orbit_proto::seal::SealKey;
use orbit_proto::{ActionRequest, ActionResult, Order, Progress, ask, rpc};
use uuid::Uuid;

use super::{
    Context, cancellation, dispatch, dispatch_owned, journal::Journal, node_remove, progress,
};
use crate::orders::{ClaimBusy, OrderDelivery, OrderHandler, should_stop_self};

/// How long a started swap may take to restart this agent. Must be at least as long as the swap's
/// `systemctl` [`agent_install::swap::COMMAND_LIMIT`] so a slow restart never causes the old agent
/// to reopen and take new orders right before systemd stops it.
const SWAP_RESTART_WAIT: Duration =
    Duration::from_secs(agent_install::swap::COMMAND_LIMIT.as_secs() + 30);
const _: () = assert!(SWAP_RESTART_WAIT.as_secs() >= agent_install::swap::COMMAND_LIMIT.as_secs());
/// How long the swap waits for background host changes (firewall reconcile, Instance wake and
/// idle sleep) to end. A stuck one cannot hold the update back forever; the restart cuts it off and
/// the next run of its loop redoes it.
const BACKGROUND_SETTLE: Duration = Duration::from_secs(120);
/// Give short orders time to finish without fencing new orders for the full drain during a check.
const ORDER_DRAIN_LIMIT: Duration = Duration::from_secs(3);
/// How long a prepared swap waits, in all, for the orders in flight, background host changes and
/// the flush before it gives up and reopens the agent to orders. Well below the Hub's 120s
/// swap wait, so the Hub reads the refusal instead of an unconfirmed swap, and below the 90s
/// a task's `tasks.sync` waits for its order.
const SWAP_DRAIN_LIMIT: Duration = Duration::from_secs(30);
/// Tries to store the receipt of an order that prepared a swap. Without a stored receipt the
/// swap does not start.
const SWAP_RECEIPT_TRIES: usize = 3;
/// Tries to acknowledge the order that prepared a swap. A lost acknowledgement is answered from
/// the journal after the restart, so the swap starts either way.
const SWAP_ACK_TRIES: usize = 3;

/// Runs one opened order: [`dispatch`] in the agent, a stand-in in tests.
pub type Runner = fn(&Context, &ActionRequest) -> ActionResult;

/// Where this node reads orders and writes receipts.
#[derive(Clone)]
pub struct Bus {
    /// The connection that brings the orders, and takes their receipts and the phase reports of a running one.
    pub uplink: Uplink,
    pub prefix: String,
    pub node: String,
    pub journal: Journal,
    /// Wakes the observer after each action, so the node's state is read again at once.
    pub changed: Arc<tokio::sync::Notify>,
    /// The orders running now, by id.
    pub running: Running,
    /// Opens each order's sealed params.
    pub seal: Arc<SealKey>,
}

/// The orders this agent runs now, and whether it takes new ones.
#[derive(Clone, Debug, Default)]
pub struct Running(Arc<Orders>);

#[derive(Debug, Default)]
struct Orders {
    state: Mutex<State>,
    /// Wakes [`Running::drain`] when the last running order or background change ends.
    idle: tokio::sync::Notify,
    /// Wakes the pull loop when the agent takes orders again.
    opened: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct State {
    /// The running orders, by id.
    running: HashMap<String, Arc<OutputCancel>>,
    /// Set while the agent waits to restart itself: no new order starts.
    draining: bool,
    /// Set while a single swap owns the drain-and-restart lifecycle, guarding against concurrent
    /// swaps.
    swapping: bool,
    /// Monotonic token identifying the active swap so an abandoned or timed-out swap cannot reopen
    /// the agent during a newer swap.
    swap_generation: u64,
    /// Set once the orders ended and the swap is next: no new background change starts.
    closed: bool,
    /// Background host changes running now.
    background: usize,
    /// Replica relays whose thread still lives ([`Running::hold_relay`]).
    relays: usize,
}

/// How a swap attempt ended; see [`swap_when_drained`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Swap {
    /// The installer launched.
    Started,
    /// The installer did not launch; the agent takes orders again.
    NotStarted,
    /// A replica relay still streams from this node; the installer did not launch and the agent
    /// stays closed until the caller recorded the refusal ([`refuse_busy`]).
    Busy,
    /// Orders, background host changes or the flush outlasted the drain deadline, for the reason
    /// given; the installer did not launch and the agent stays closed until the caller recorded the
    /// refusal ([`refuse`]).
    Undrained(Option<orbit_proto::BusyReason>, String),
}

/// How far [`Running::drain`] got by its deadline.
#[derive(Debug, PartialEq, Eq)]
enum Drained {
    /// No order runs and the background host changes ended.
    Settled,
    /// No order runs, but background host changes still ran after `settle`; the restart cuts
    /// them off.
    Unsettled,
    /// The deadline passed first, for the reason given.
    Late(Option<orbit_proto::BusyReason>, String),
}

impl Running {
    pub(super) fn claim(&self, order: &str) -> Result<RunningOrder, ClaimBusy> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.running.contains_key(order) {
            return Err(ClaimBusy::Running);
        }
        if state.draining {
            return Err(ClaimBusy::Draining);
        }
        let signal = Arc::<OutputCancel>::default();
        state.running.insert(order.to_owned(), Arc::clone(&signal));
        Ok(RunningOrder {
            running: self.clone(),
            order: order.to_owned(),
            signal,
        })
    }

    /// Atomically claims the agent's single swap slot and stops new orders. The order that
    /// prepares a swap calls this before it leaves the running set, so no new order or competing
    /// swap starts in between. Returns `None` if another swap is already pending.
    fn try_begin_swap(&self) -> Option<u64> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.swapping {
            return None;
        }
        state.draining = true;
        state.swapping = true;
        state.swap_generation = state.swap_generation.wrapping_add(1);
        Some(state.swap_generation)
    }

    /// Takes orders and background changes again if `generation` still owns the active swap.
    fn resume_swap(&self, generation: u64) -> bool {
        let resumed = {
            let mut state = self.0.state.lock().expect("running orders");
            if !state.swapping || state.swap_generation != generation {
                false
            } else {
                state.draining = false;
                state.closed = false;
                state.swapping = false;
                true
            }
        };
        if resumed {
            self.0.opened.notify_waiters();
        }
        resumed
    }

    /// Stops new orders.
    #[cfg(test)]
    fn stop_taking(&self) {
        self.0.state.lock().expect("running orders").draining = true;
    }

    /// Whether the agent takes new orders.
    fn taking(&self) -> bool {
        !self.0.state.lock().expect("running orders").draining
    }

    /// Waits until the agent takes orders. The pull loop waits here, so it fetches no order while
    /// the agent waits to restart itself.
    async fn wait_open(&self) {
        loop {
            let opened = self.0.opened.notified();
            tokio::pin!(opened);
            opened.as_mut().enable();
            if self.taking() {
                return;
            }
            opened.await;
        }
    }

    /// Marks a background host change, such as a firewall reconcile or an Instance wake, so the
    /// agent's restart waits for it. `None` while the swap is next: the change is left for the
    /// restarted agent.
    pub fn hold(&self) -> Option<Background> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.closed {
            return None;
        }
        state.background += 1;
        Some(Background(self.clone()))
    }

    /// Marks a replica relay that streams a snapshot to another node, so the agent's swap is
    /// refused while it lives. `None` once the swap is next: an Offer cannot slip past the
    /// decision. Orders are fenced by then, so a running Offer always gets its hold first.
    pub(in crate::executor) fn hold_relay(&self) -> Option<RelayHold> {
        let mut state = self.0.state.lock().expect("running orders");
        if state.closed {
            return None;
        }
        state.relays += 1;
        Some(RelayHold(self.clone()))
    }

    /// Whether no replica relay lives. Checked before the drain, to refuse at once, and again as
    /// the final swap decision: under the lock [`Running::hold_relay`] takes, after the drain
    /// closed the agent, so none opens after it.
    fn relays_idle(&self) -> bool {
        self.0.state.lock().expect("running orders").relays == 0
    }

    /// The replica relays alive now.
    #[cfg(test)]
    pub(in crate::executor) fn relays_now(&self) -> usize {
        self.0.state.lock().expect("running orders").relays
    }

    /// Waits until `done` holds, woken by [`Orders::idle`].
    async fn until_idle(&self, done: impl Fn(&mut State) -> bool) {
        loop {
            let idle = self.0.idle.notified();
            tokio::pin!(idle);
            // Registered before the check, so work that ends in between still wakes the wait.
            idle.as_mut().enable();
            if done(&mut self.0.state.lock().expect("running orders")) {
                return;
            }
            idle.await;
        }
    }

    /// Gives running orders up to [`ORDER_DRAIN_LIMIT`] to finish, then stops new background
    /// changes and waits up to `settle` for them to end, all by `deadline`. The agent's own
    /// restart waits here, so it cuts off no order. New orders stay refused until
    /// [`Running::resume_swap`] or [`Running::resume`].
    async fn drain(&self, settle: Duration, deadline: tokio::time::Instant) -> Drained {
        let orders = self.until_idle(|state| {
            state.draining = true;
            state.running.is_empty()
        });
        let orders_by = deadline.min(tokio::time::Instant::now() + ORDER_DRAIN_LIMIT);
        if tokio::time::timeout_at(orders_by, orders).await.is_err() {
            let state = self.0.state.lock().expect("running orders");
            let mut ids: Vec<&str> = state.running.keys().map(String::as_str).collect();
            ids.sort_unstable();
            return Drained::Late(
                Some(orbit_proto::BusyReason::ActiveOrders),
                format!("orders still ran: {}", ids.join(", ")),
            );
        }
        let background = self.until_idle(|state| {
            state.closed = true;
            state.background == 0
        });
        let settle_by = deadline.min(tokio::time::Instant::now() + settle);
        if tokio::time::timeout_at(settle_by, background).await.is_ok() {
            Drained::Settled
        } else if settle_by < deadline {
            Drained::Unsettled
        } else {
            Drained::Late(None, "background host changes still ran".into())
        }
    }

    /// Whether nothing runs and no swap is next.
    pub fn is_idle(&self) -> bool {
        let state = self.0.state.lock().expect("running orders");
        state.running.is_empty()
            && state.background == 0
            && state.relays == 0
            && !state.swapping
            && !state.draining
    }

    /// Takes no more orders and starts no more background changes, and waits up to `limit` for those that run: the agent
    /// starts again as its node's identity.
    pub async fn close(&self, limit: Duration) {
        let deadline = tokio::time::Instant::now() + limit;
        let drained = self.drain(limit, deadline).await;
        if drained != Drained::Settled {
            tracing::warn!(
                ?drained,
                "the agent starts again before all of its work ended"
            );
        }
    }

    /// Takes orders and background changes again, after a restart that did not happen.
    #[cfg(test)]
    fn resume(&self) {
        {
            let mut state = self.0.state.lock().expect("running orders");
            state.draining = false;
            state.closed = false;
            state.swapping = false;
            state.swap_generation = state.swap_generation.wrapping_add(1);
        }
        self.0.opened.notify_waiters();
    }

    /// What became of the order `id` ([`Journal::outcome`]). No order ends while it looks.
    pub(super) fn outcome(
        &self,
        journal: &Journal,
        id: &str,
    ) -> Result<rpc::OrderOutcomeReply, String> {
        let state = self.0.state.lock().expect("running orders");
        journal.outcome(id, state.running.contains_key(id))
    }

    /// Signals work in flight or durably fences an order that has yet to start.
    pub(super) fn cancel(
        &self,
        journal: &Journal,
        call: rpc::CancelOrder,
    ) -> Result<rpc::CancelOrderReply, String> {
        use rpc::CancelOrderReply::{Fenced, Finished, Recovering, Signaled};

        if !orbit_proto::is_order_id(&call.id) {
            return Err("validation.failed: invalid order id".into());
        }
        let state = self.0.state.lock().expect("running orders");
        let entry = journal
            .get(&call.id)
            .map_err(|err| format!("operation.cancel_failed: could not read the journal: {err}"))?;
        if entry.as_ref().is_some_and(|entry| entry.result.is_some()) {
            return Ok(Finished);
        }
        if let Some(signal) = state.running.get(&call.id) {
            signal.cancel();
            return Ok(Signaled);
        }
        if entry.is_some() {
            return Ok(Recovering);
        }
        let result = ActionResult::failure(Uuid::nil(), rpc::cancelled());
        journal
            .put(&call.id, &call.kind, &result)
            .map_err(|_| "operation.cancel_failed: could not fence the order".to_owned())?;
        Ok(Fenced)
    }
}

/// A background host change in progress; see [`Running::hold`].
#[must_use]
pub struct Background(Running);

impl Drop for Background {
    fn drop(&mut self) {
        let orders = &(self.0).0;
        let mut state = orders.state.lock().expect("running orders");
        state.background -= 1;
        if state.background == 0 {
            orders.idle.notify_waiters();
        }
    }
}

/// A live replica relay; see [`Running::hold_relay`]. Dropped when its relay thread ends, by
/// completion, error, cancellation, timeout or panic.
#[must_use]
pub(in crate::executor) struct RelayHold(Running);

impl Drop for RelayHold {
    fn drop(&mut self) {
        let orders = &(self.0).0;
        let mut state = orders.state.lock().expect("running orders");
        state.relays -= 1;
        if state.relays == 0 {
            orders.idle.notify_waiters();
        }
    }
}

pub(crate) struct RunningOrder {
    running: Running,
    order: String,
    signal: Arc<OutputCancel>,
}

impl Drop for RunningOrder {
    fn drop(&mut self) {
        let orders = &self.running.0;
        let mut state = orders.state.lock().expect("running orders");
        state.running.remove(&self.order);
        if state.running.is_empty() {
            orders.idle.notify_waiters();
        }
    }
}

/// A prepared self-update swap paired with its exclusive swap token. If dropped without being
/// handed to [`abandon_swap`] or [`start_swap`] (for example when writing the journal fails), its
/// staged plan file and in-process guard are cleaned up.
pub(crate) struct PreparedSwap {
    plan: Option<agent_install::swap::Plan>,
    token: Option<u64>,
}

impl PreparedSwap {
    fn new(plan: agent_install::swap::Plan) -> Self {
        Self {
            plan: Some(plan),
            token: None,
        }
    }

    fn take(&mut self) -> Option<(agent_install::swap::Plan, Option<u64>)> {
        self.plan.take().map(|plan| (plan, self.token.take()))
    }
}

impl Drop for PreparedSwap {
    fn drop(&mut self) {
        if let Some(plan) = self.plan.take() {
            agent_install::remove_plan(&agent_install::plan_path(&plan.state, plan.id));
            agent_install::release_swap(plan.id);
        }
    }
}

/// Platform hooks for Linux orders, on the shared [`OrderConsumer`] and on the message bus
/// ([`orbit_agent::bus_orders`]) alike. The handlers of one agent share its context and its running orders.
#[derive(Clone)]
pub(crate) struct LinuxOrderHandler {
    pub(super) bus: Bus,
    pub(super) ctx: Arc<Context>,
    pub(super) runner: Runner,
}

impl LinuxOrderHandler {
    /// Carries out the orders that come over the connection of `bus`, with `ctx` at hand.
    pub(crate) fn new(bus: Bus, ctx: Arc<Context>) -> Self {
        Self {
            bus,
            ctx,
            runner: dispatch,
        }
    }
}

impl OrderHandler for LinuxOrderHandler {
    type Claim = RunningOrder;
    type After = PreparedSwap;

    fn claim(&self, order_id: &str) -> Result<Self::Claim, ClaimBusy> {
        self.bus.running.claim(order_id)
    }

    async fn wait_open(&self) {
        self.bus.running.wait_open().await;
    }

    async fn execute<D: OrderDelivery>(
        &self,
        delivery: &D,
        claim: &Self::Claim,
        resuming: bool,
        _expires_at: chrono::DateTime<chrono::Utc>,
        request: ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<Self::After>) {
        self.execute_order(delivery, claim, resuming, request, ack_wait)
            .await
    }

    fn before_release(&self, after: Option<&mut Self::After>) {
        if let Some(swap) = after {
            // Closed before this order leaves the running set: no new order or competing swap
            // starts before this swap runs.
            swap.token = self.bus.running.try_begin_swap();
        }
    }

    fn receipt_tries(&self, after: Option<&Self::After>) -> usize {
        if after.is_some() {
            SWAP_RECEIPT_TRIES
        } else {
            1
        }
    }

    fn ack_tries(&self, after: Option<&Self::After>) -> usize {
        if after.is_some() { SWAP_ACK_TRIES } else { 1 }
    }

    async fn on_receipt_failed(&self, after: Option<Self::After>) {
        if let Some(mut swap) = after
            && let Some((plan, token)) = swap.take()
        {
            abandon_swap(&self.bus, &self.ctx, plan, token).await;
        }
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        fresh: bool,
        acked: bool,
        after: Option<Self::After>,
    ) {
        if !acked && after.is_some() {
            tracing::warn!(
                id = %order.id,
                "order not acknowledged; the journal answers it after the restart"
            );
        }
        if let Some(mut swap) = after
            && let Some((plan, token)) = swap.take()
        {
            start_swap(&self.bus, &self.ctx, plan, token).await;
        }
        if fresh {
            self.bus.changed.notify_one();
        }
        // Another broker takes the connection away that may have brought this order, so the Hub needs the answer first.
        super::hub_switch::settled(&self.ctx, &order.kind).await;
        // Work that must happen after the Hub has the answer. Trigger on a journaled redelivery
        // too (`fresh == false`): if an earlier delivery journaled `node.remove` but failed to store
        // its receipt, the agent stayed running and must stop once the receipt finally lands.
        if should_stop_self(&order.kind, result) {
            if acked {
                // Best-effort flush before stopping; never block forever if the Hub has
                // already revoked this node's NATS key and kicked its connection.
                let _ = tokio::time::timeout(Duration::from_secs(2), flush(&self.bus.uplink)).await;
            }
            let ctx = Arc::clone(&self.ctx);
            let firewall = node_remove::FirewallCleanup::from_result(result);
            let _ =
                tokio::task::spawn_blocking(move || node_remove::stop_self(&ctx, firewall)).await;
        }
    }
}

/// Sends what the NATS connection still holds. An answer over the message bus does not wait in the client.
async fn flush(uplink: &Uplink) {
    if let Some(client) = uplink.nats() {
        let _ = client.flush().await;
    }
}

/// Gives up a swap whose order's receipt was never stored: the running version stays, the install
/// record says why, and the agent takes orders again if this swap owned the drain.
async fn abandon_swap(
    bus: &Bus,
    ctx: &Arc<Context>,
    plan: agent_install::swap::Plan,
    token: Option<u64>,
) {
    let ctx = Arc::clone(ctx);
    let _ = tokio::task::spawn_blocking(move || {
        agent_install::abandon(
            &super::tools::install_node(&ctx),
            &plan,
            "tool.agent_swap_receipt_unconfirmed",
            "the order's receipt was not stored, so the swap did not start",
        );
    })
    .await;
    if let Some(generation) = token {
        bus.running.resume_swap(generation);
    }
}

/// Starts the agent Tool's swap an action prepared, after its answer is in the journal, its
/// receipt stored and its order acknowledged. The swap restarts the agent; an order that comes
/// back after that gets the journal's answer, never a second swap.
async fn start_swap(
    bus: &Bus,
    ctx: &Arc<Context>,
    plan: agent_install::swap::Plan,
    token: Option<u64>,
) {
    let Some(generation) = token else {
        tracing::warn!(
            id = %plan.id,
            "another agent swap is already pending; abandoning competing swap"
        );
        let ctx = Arc::clone(ctx);
        let _ = tokio::task::spawn_blocking(move || {
            agent_install::abandon_busy(
                &super::tools::install_node(&ctx),
                &plan,
                Some(orbit_proto::BusyReason::SwapPending),
                "another agent swap is already pending",
            );
        })
        .await;
        return;
    };
    let plan_id = plan.id;
    let node = super::tools::install_node(ctx);
    let (launch_node, launch_plan) = (node.clone(), plan.clone());
    let uplink = bus.uplink.clone();
    let swap = swap_when_drained(
        &bus.running,
        generation,
        async move { flush(&uplink).await },
        move || agent_install::start(&launch_node, &launch_plan),
        move || agent_install::release_swap(plan_id),
        BACKGROUND_SETTLE,
        SWAP_DRAIN_LIMIT,
        SWAP_RESTART_WAIT,
    )
    .await;
    match swap {
        Swap::Busy => refuse_busy(&bus.running, generation, node, plan).await,
        Swap::Undrained(busy, reason) => {
            refuse(&bus.running, generation, node, plan, busy, reason).await
        }
        Swap::Started | Swap::NotStarted => {}
    }
}

/// [`refuse`] because a replica transfer kept `plan`'s swap from starting.
async fn refuse_busy(
    running: &Running,
    generation: u64,
    node: agent_install::Node,
    plan: agent_install::swap::Plan,
) {
    let reason = "a development replica transfer still streams from this node";
    let busy = Some(orbit_proto::BusyReason::ReplicaTransfer);
    refuse(running, generation, node, plan, busy, reason.into()).await;
}

/// Records `tool.agent_update_busy` with `busy` and `reason` for `plan`'s swap, removes its plan
/// file and releases the swap guard, then takes orders again if `generation` still owns the swap.
/// The caller retries the update later; no update is scheduled here.
async fn refuse(
    running: &Running,
    generation: u64,
    node: agent_install::Node,
    plan: agent_install::swap::Plan,
    busy: Option<orbit_proto::BusyReason>,
    reason: String,
) {
    let _ = tokio::task::spawn_blocking(move || {
        agent_install::abandon_busy(&node, &plan, busy, &reason);
    })
    .await;
    running.resume_swap(generation);
}

/// Refuses at once, without draining, when a replica relay already lives ([`Swap::Busy`]).
/// Otherwise gives orders up to [`ORDER_DRAIN_LIMIT`] to end and waits for background changes (at most
/// `settle`), flushes, then runs `start` on a blocking thread unless a replica relay an Offer
/// opened meanwhile still lives ([`Swap::Busy`]). The drain and the flush share one deadline,
/// `drain_limit` from now: whatever still runs then refuses the swap ([`Swap::Undrained`]) and
/// is never cut off. A swap that did not start opens the agent to orders at once; one that started
/// but did not restart the agent within `restart_wait` does so then.
#[expect(
    clippy::too_many_arguments,
    reason = "each wait is injected so tests run in milliseconds"
)]
async fn swap_when_drained(
    running: &Running,
    generation: u64,
    flush: impl Future<Output = ()>,
    start: impl FnOnce() -> bool + Send + 'static,
    on_restart_timeout: impl FnOnce() + Send + 'static,
    settle: Duration,
    drain_limit: Duration,
    restart_wait: Duration,
) -> Swap {
    // A live transfer refuses the swap now: the Hub reads the refusal only within its swap
    // wait. Orders are fenced already, so the refusal reopens them at once.
    if !running.relays_idle() {
        tracing::warn!("a replica relay streams from this node; refusing the agent swap");
        return Swap::Busy;
    }
    // The swap restarts this agent: the orders in flight end first, and no new one starts. Each of
    // them journals its answer before it leaves `running`, so a receipt the restart loses is
    // answered from the journal.
    let started = tokio::time::Instant::now();
    let deadline = started + drain_limit;
    match running.drain(settle, deadline).await {
        Drained::Settled => {}
        Drained::Unsettled => tracing::warn!(
            ?settle,
            "background host changes did not end in time; the restart cuts them off"
        ),
        Drained::Late(busy, reason) => {
            let elapsed = started.elapsed();
            tracing::warn!(?elapsed, %reason, "the drain outlasted its deadline; refusing the agent swap");
            return Swap::Undrained(busy, format!("{reason} after {elapsed:?}"));
        }
    }
    if tokio::time::timeout_at(deadline, flush).await.is_err() {
        tracing::warn!(
            ?drain_limit,
            "the flush outlasted the drain deadline; refusing the agent swap"
        );
        return Swap::Undrained(
            None,
            format!("the flush did not end within {drain_limit:?}"),
        );
    }
    // Orders are fenced and the drain closed the agent, so no relay opens after this check.
    if !running.relays_idle() {
        tracing::warn!("a replica relay still streams from this node; refusing the agent swap");
        return Swap::Busy;
    }
    let started = tokio::task::spawn_blocking(start).await.unwrap_or(false);
    if !started {
        tracing::warn!("the agent swap did not start; taking orders again");
        running.resume_swap(generation);
        return Swap::NotStarted;
    }
    let running = running.clone();
    tokio::spawn(async move {
        tokio::time::sleep(restart_wait).await;
        if running.resume_swap(generation) {
            on_restart_timeout();
            tracing::warn!("the agent swap did not restart this agent; taking orders again");
        }
    });
    Swap::Started
}

impl LinuxOrderHandler {
    /// Runs the action on a blocking thread and keeps the order alive with progress
    /// acknowledgements. Also returns the swap an agent Tool write prepared on that thread.
    async fn execute_order<D: OrderDelivery>(
        &self,
        delivery: &D,
        active: &RunningOrder,
        resuming: bool,
        req: ActionRequest,
        ack_wait: Duration,
    ) -> (ActionResult, Option<PreparedSwap>) {
        let ctx = Arc::clone(&self.ctx);
        let runner = self.runner;
        let (phases_tx, mut phases) = tokio::sync::mpsc::unbounded_channel::<Progress>();
        let order_id = active.order.clone();
        let signal = Arc::clone(&active.signal);
        let mut work = tokio::task::spawn_blocking(move || {
            struct ZeroizingRequest(Option<ActionRequest>);
            impl Drop for ZeroizingRequest {
                fn drop(&mut self) {
                    if let Some(req) = &mut self.0 {
                        orbit_proto::seal::zeroize_value(&mut req.params);
                    }
                }
            }
            let mut req = ZeroizingRequest(Some(req));
            let _cancel = cancellation::scope(signal);
            if !resuming && let Err(error) = cancellation::checkpoint() {
                let id = req.0.as_ref().map_or_else(Uuid::nil, |r| r.id);
                return (ActionResult::failure(id, error), None);
            }
            let _scope = progress::scope(
                &order_id,
                Box::new(move |p| {
                    let _ = phases_tx.send(p);
                }),
            );
            let result = if std::ptr::fn_addr_eq(runner, dispatch as Runner) {
                dispatch_owned(&ctx, req.0.take().expect("request present"))
            } else {
                runner(&ctx, req.0.as_ref().expect("request present"))
            };
            (result, agent_install::take_pending().map(PreparedSwap::new))
        });
        let forward = async {
            loop {
                tokio::select! {
                    done = &mut work => {
                        // Phases reported just before the end still go out, in order.
                        while let Ok(p) = phases.try_recv() {
                            publish_progress(&self.bus.uplink, &p).await;
                        }
                        return done.unwrap_or_else(|err| {
                            (
                                ActionResult::failure(
                                    Uuid::nil(),
                                    orbit_redact::redact_credentials(&format!("action panicked: {err}")),
                                ),
                                None,
                            )
                        });
                    }
                    Some(p) = phases.recv() => publish_progress(&self.bus.uplink, &p).await,
                }
            }
        };
        with_progress_ack(delivery, ack_wait, forward).await
    }
}

/// Sends one phase report. A lost one changes nothing: the receipt names every phase.
async fn publish_progress(uplink: &Uplink, p: &Progress) {
    tracing::info!(order = %p.order, phase = %p.phase, state = %p.state, seconds = ?p.seconds, "phase");
    if let Ok(body) = serde_json::to_vec(p)
        && let Err(err) = uplink.tell(ask::PROGRESS, body).await
    {
        tracing::debug!(%err, order = %p.order, "progress not sent");
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context as _;
    use async_nats::jetstream;
    use chrono::Utc;
    use futures::StreamExt as _;
    use orbit_proto::{Receipt, action, stream, subject};

    use super::*;
    use crate::orders::{ACK_WAIT, JetStreamReceipts, OrderConsumer};
    use crate::test_nats::Nats;

    /// Pulls and runs orders until the connection ends, with `runner` carrying out each, on a consumer whose acknowledgement wait is
    /// `ack_wait`.
    async fn run_with(
        bus: Bus,
        ctx: Arc<Context>,
        runner: Runner,
        ack_wait: Duration,
    ) -> anyhow::Result<()> {
        let client = bus.uplink.nats();
        let js =
            jetstream::new(client.context("only a NATS connection brings orders from JetStream")?);
        let prefix = bus.prefix.clone();
        let consumer = Arc::new(OrderConsumer {
            node: bus.node.clone(),
            journal: bus.journal.clone(),
            seal: Arc::clone(&bus.seal),
            receipts: JetStreamReceipts::new(js.clone(), prefix.clone(), bus.node.clone()),
            handler: LinuxOrderHandler { bus, ctx, runner },
        });
        consumer.run(&js, &prefix, ack_wait).await
    }

    async fn run(bus: Bus, ctx: Arc<Context>) -> anyhow::Result<()> {
        run_with(bus, ctx, dispatch, ACK_WAIT).await
    }

    static IMPORTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// An import that loads for 10 s; every other order answers at once.
    fn slow_import(_: &Context, req: &ActionRequest) -> ActionResult {
        if req.kind == action::DATABASE_IMPORT {
            IMPORTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(Duration::from_secs(10));
            return ActionResult::success(req.id, serde_json::json!({"outcome": "ok"}));
        }
        ActionResult::success(req.id, serde_json::json!({"kind": req.kind}))
    }

    /// Phase reports go over the message bus in order. One that the Hub does not take, and a Hub that is away, hold up nothing.
    #[tokio::test]
    async fn progress_goes_over_the_bus_in_order_and_never_holds_up_the_order() {
        use crate::test_bus::{Line, eventually};

        let mut line = Line::start().await;
        let heard = Arc::new(Mutex::new(Vec::new()));
        let told = Arc::clone(&heard);
        let answer = move |report: &[u8]| {
            let report: Progress = serde_json::from_slice(report).unwrap();
            let refused = report.phase == "refused";
            told.lock().unwrap().push(report.phase);
            if refused {
                return Err(orbit_bus_proto::Refusal::new("hub.failed", "synthetic"));
            }
            Ok(b"null".to_vec())
        };
        line.answer(ask::PROGRESS, answer).await;
        let report = |phase: &str| Progress {
            order: "op.0".into(),
            phase: phase.into(),
            state: "running".into(),
            seconds: None,
            detail: None,
        };
        let uplink = line.uplink();
        for phase in ["one", "refused", "two"] {
            publish_progress(&uplink, &report(phase)).await;
        }
        assert_eq!(*heard.lock().unwrap(), ["one", "refused", "two"]);
        line.cut().await;
        let hub = line.node.hub();
        eventually("the Hub is away", || {
            *hub.borrow() == orbit_bus_proto::control::HubPresence::Offline
        })
        .await;
        let began = std::time::Instant::now();
        publish_progress(&uplink, &report("nobody")).await;
        assert!(began.elapsed() < Duration::from_secs(1));
    }

    /// A broker relocation switches an agent through the broker it leaves. The Hub waits for that order's receipt there,
    /// so the agent moves only once the receipt is stored and the order acknowledged.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_switched_agent_answers_on_the_old_broker_before_it_moves() {
        let (old, new) = tokio::join!(Nats::start(), Nats::start());
        let (prefix, node) = ("orbit", "n1");
        let hub = async_nats::connect(&old.url).await.unwrap();
        let js = jetstream::new(hub.clone());
        let mut consumer = node_queue(&js, prefix, node, Duration::from_secs(30)).await;
        let mut receipts = hub
            .subscribe(subject::receipts(prefix, node))
            .await
            .unwrap();
        let client = async_nats::connect(&old.url).await.unwrap();
        let mut ctx = crate::executor::tests::ctx();
        ctx.broker = crate::executor::hub_switch::Broker::new(&old.url);
        ctx.broker.connected(client.clone(), &old.url);
        ctx.link = Some(crate::executor::Link::new(Uplink::over_nats(
            client.clone(),
            prefix,
            node,
        )));
        let state = ctx.roles.state.clone();
        let journal_dir = tempfile::tempdir().unwrap();
        let seal = Arc::new(SealKey::generate());
        let bus = Bus {
            uplink: Uplink::over_nats(client.clone(), prefix, node),
            prefix: prefix.into(),
            node: node.into(),
            journal: Journal::open(journal_dir.path()).unwrap(),
            changed: Arc::default(),
            running: Running::default(),
            seal: Arc::clone(&seal),
        };
        tokio::spawn(run(bus, Arc::new(ctx)));
        let step =
            serde_json::json!({"operation_id": Uuid::from_u128(7), "step_id": "nats-relocate"});
        let mut prepare = step.clone();
        prepare["destination"] = serde_json::json!({"nats_url": new.url});
        prepare["deadline"] = serde_json::json!(Utc::now() + chrono::TimeDelta::minutes(5));
        for (id, kind, params) in [
            (
                "op-1.hub-switch.prepare.0",
                action::HUB_SWITCH_PREPARE,
                prepare,
            ),
            (
                "op-1.hub-switch.execute.0",
                action::HUB_SWITCH_EXECUTE,
                step,
            ),
        ] {
            let expires = Utc::now() + chrono::TimeDelta::minutes(1);
            let order = Order::sealed(
                id.into(),
                kind.into(),
                node,
                &params,
                expires,
                &seal.public(),
            )
            .unwrap();
            js.publish(
                subject::orders(prefix, node),
                serde_json::to_vec(&order).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
            let message = tokio::time::timeout(Duration::from_secs(10), receipts.next())
                .await
                .unwrap_or_else(|_| panic!("the old broker carries no receipt of {kind}"))
                .unwrap();
            let receipt: Receipt = serde_json::from_slice(&message.payload).unwrap();
            assert_eq!(receipt.order, id);
            assert!(receipt.result.ok, "{:?}", receipt.result);
        }
        let port = new.url.rsplit(':').next().unwrap().parse::<u16>().unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while client.server_info().port != port {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the agent follows the switched broker");
        let info = consumer.info().await.unwrap();
        assert_eq!(
            (info.num_pending, info.num_ack_pending),
            (0, 0),
            "the old broker still holds the order"
        );
        let _ = std::fs::remove_dir_all(state);
    }

    /// The streams of a fleet's bus and `node`'s order consumer, as the Hub makes them.
    async fn node_queue(
        js: &jetstream::Context,
        prefix: &str,
        node: &str,
        ack_wait: Duration,
    ) -> jetstream::consumer::PullConsumer {
        let queue = |name: String, subject: String| jetstream::stream::Config {
            name,
            subjects: vec![subject],
            retention: jetstream::stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        };
        let orders = js
            .create_stream(queue(stream::orders(prefix), subject::orders_all(prefix)))
            .await
            .unwrap();
        js.create_stream(queue(
            stream::receipts(prefix),
            subject::receipts_all(prefix),
        ))
        .await
        .unwrap();
        orders
            .create_consumer(jetstream::consumer::pull::Config {
                durable_name: Some(stream::node_consumer(node)),
                filter_subject: subject::orders(prefix, node),
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                ack_wait,
                max_ack_pending: stream::ORDER_ACK_PENDING,
                ..Default::default()
            })
            .await
            .unwrap()
    }

    /// Through a real JetStream with a 3 s acknowledgement wait: an import that loads more than three times as long keeps
    /// its order alive with progress acknowledgements and is never sent again, while a ping sent after it on the same node
    /// runs and answers first. The wait leaves room for a CI runner that stalls for a second or two, and, as in the agent,
    /// the ping's journal writes hold up another thread than the acknowledgements.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_long_import_keeps_its_order_alive_while_another_order_runs() {
        let nats = Nats::start().await;
        let (prefix, node) = ("orbit", "n1");
        let client = async_nats::connect(&nats.url).await.unwrap();
        let js = jetstream::new(client.clone());
        let ack_wait = Duration::from_secs(3);
        node_queue(&js, prefix, node, ack_wait).await;
        let mut receipts = client
            .subscribe(subject::receipts(prefix, node))
            .await
            .unwrap();
        let journal_dir = tempfile::tempdir().unwrap();
        let seal = Arc::new(SealKey::generate());
        let bus = Bus {
            uplink: Uplink::over_nats(client.clone(), prefix, node),
            prefix: prefix.into(),
            node: node.into(),
            journal: Journal::open(journal_dir.path()).unwrap(),
            changed: Arc::default(),
            running: Running::default(),
            seal: Arc::clone(&seal),
        };
        let ctx = Arc::new(crate::executor::tests::ctx());
        tokio::spawn(run_with(bus, ctx, slow_import, ack_wait));
        let send = async |id: &str, kind: &str| {
            let order = Order::sealed(
                id.into(),
                kind.into(),
                node,
                &serde_json::json!({}),
                Utc::now() + chrono::TimeDelta::minutes(1),
                &seal.public(),
            )
            .unwrap();
            js.publish(
                subject::orders(prefix, node),
                serde_json::to_vec(&order).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        };
        let started = std::time::Instant::now();
        send("op-1.database.import.0", action::DATABASE_IMPORT).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        send("op-2.ping.0", action::PING).await;
        let next = async |receipts: &mut async_nats::Subscriber| {
            let message = tokio::time::timeout(Duration::from_secs(20), receipts.next())
                .await
                .expect("a receipt arrives")
                .unwrap();
            serde_json::from_slice::<Receipt>(&message.payload).unwrap()
        };
        let first = next(&mut receipts).await;
        assert_eq!(first.order, "op-2.ping.0", "the ping waited for the import");
        assert!(started.elapsed() < Duration::from_secs(6));
        // Three acknowledgement waits into the load, the import is still delivered once and pending.
        tokio::time::sleep((ack_wait * 3).saturating_sub(started.elapsed())).await;
        let mut consumer: jetstream::consumer::PullConsumer = js
            .get_consumer_from_stream(stream::node_consumer(node), stream::orders(prefix))
            .await
            .unwrap();
        let info = consumer.info().await.unwrap();
        assert_eq!(info.num_ack_pending, 1, "the import is still running");
        assert_eq!(info.num_redelivered, 0, "the import's order came back");
        let second = next(&mut receipts).await;
        assert_eq!(second.order, "op-1.database.import.0");
        assert!(second.result.ok);
        assert!(started.elapsed() >= Duration::from_secs(10));
        assert_eq!(IMPORTS.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Once an order prepared a swap, the on-demand pull loop fetches no further order until the
    /// agent takes orders again.
    #[tokio::test]
    async fn the_pull_loop_takes_no_order_while_a_swap_is_pending() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use orbit_proto::jetstream::{
            PullBackoff, PullSource, PullStep, pull_on_demand_with_backoff,
        };

        struct ChannelPull(futures::channel::mpsc::UnboundedReceiver<&'static str>);

        impl PullSource for ChannelPull {
            type Message = &'static str;
            type Error = &'static str;

            async fn pull_one(&mut self) -> PullStep<Self::Message, Self::Error> {
                match self.0.next().await {
                    Some(item) => PullStep::Message(item),
                    None => PullStep::Fatal("order stream ended"),
                }
            }
        }

        let running = Running::default();
        let (tx, rx) = futures::channel::mpsc::unbounded::<&'static str>();
        let mut source = ChannelPull(rx);
        let handled = Arc::new(AtomicUsize::new(0));
        // The agent Tool's order is still running when it closes the agent to new orders.
        let install = running.claim("op.tool-install.0").unwrap();
        running.stop_taking();
        drop(install);
        tx.unbounded_send("op.ping.0").unwrap();
        let loop_running = running.clone();
        let counter = Arc::clone(&handled);
        let pulling = tokio::spawn(async move {
            pull_on_demand_with_backoff(
                crate::orders::ORDER_SLOTS,
                PullBackoff::new(Duration::from_millis(10), Duration::from_millis(50)),
                || loop_running.wait_open(),
                &mut source,
                move |_| {
                    let counter = Arc::clone(&counter);
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            handled.load(Ordering::SeqCst),
            0,
            "an order was pulled while draining"
        );

        running.resume();
        tokio::time::timeout(Duration::from_secs(5), async {
            while handled.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the order is pulled once the agent takes orders again");
        drop(tx);
        assert!(
            pulling.await.unwrap().is_err(),
            "the loop ends with the stream"
        );
    }

    /// The swap waits for background host changes, at most `settle`; none starts meanwhile.
    #[tokio::test]
    async fn the_swap_waits_for_background_changes_up_to_a_bound() {
        let running = Running::default();
        let reconcile = running.hold().expect("no swap pending");
        let mut drained = std::pin::pin!(running.drain(Duration::from_secs(60), far()));
        assert!(futures::poll!(&mut drained).is_pending());
        assert!(
            running.hold().is_none(),
            "a change started while the swap is next"
        );
        drop(reconcile);
        assert_eq!(
            futures::poll!(&mut drained),
            std::task::Poll::Ready(Drained::Settled)
        );

        // A stuck change cannot hold the update back forever.
        running.resume();
        let _stuck = running.hold().unwrap();
        assert_eq!(
            running.drain(Duration::from_millis(50), far()).await,
            Drained::Unsettled
        );
        running.resume();
        assert!(running.hold().is_some());
    }

    /// A swap that does not start opens the agent to orders at once; one that started keeps it
    /// closed until the restart wait ran out, and refuses concurrent swap attempts meanwhile.
    #[tokio::test]
    async fn a_swap_that_does_not_start_takes_orders_again() {
        let running = Running::default();
        let token = running.try_begin_swap().unwrap();
        assert!(
            running.try_begin_swap().is_none(),
            "a second swap must not start concurrently"
        );
        let started = swap_when_drained(
            &running,
            token,
            async {},
            || false,
            || {},
            Duration::from_secs(1),
            SWAP_DRAIN_LIMIT,
            Duration::from_secs(60),
        )
        .await;
        assert_eq!(started, Swap::NotStarted);
        assert!(running.claim("op.ping.0").is_ok());
        assert!(running.hold().is_some());

        let token = running.try_begin_swap().unwrap();
        let flushed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&flushed);
        let seen_timeout = Arc::clone(&timed_out);
        let started = swap_when_drained(
            &running,
            token,
            async move { seen.store(true, std::sync::atomic::Ordering::SeqCst) },
            || true,
            move || seen_timeout.store(true, std::sync::atomic::Ordering::SeqCst),
            Duration::from_secs(1),
            SWAP_DRAIN_LIMIT,
            Duration::from_millis(100),
        )
        .await;
        assert_eq!(started, Swap::Started);
        assert!(
            flushed.load(std::sync::atomic::Ordering::SeqCst),
            "the swap started before the flush"
        );
        assert!(matches!(
            running.claim("op.ping.1"),
            Err(ClaimBusy::Draining)
        ));
        // A stale token cannot reopen the agent early.
        assert!(!running.resume_swap(token.wrapping_sub(1)));
        assert!(matches!(
            running.claim("op.ping.1"),
            Err(ClaimBusy::Draining)
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            timed_out.load(std::sync::atomic::Ordering::SeqCst),
            "restart timeout callback ran"
        );
        assert!(
            running.claim("op.ping.1").is_ok(),
            "the agent never took orders again"
        );
    }

    #[test]
    fn swap_restart_wait_covers_swap_command_limit() {
        assert!(std::hint::black_box(SWAP_RESTART_WAIT) >= agent_install::swap::COMMAND_LIMIT);
    }

    #[test]
    fn an_order_runs_once_at_a_time() {
        let running = Running::default();
        let active = running.claim("op.0").unwrap();
        assert!(
            matches!(running.claim("op.0"), Err(ClaimBusy::Running)),
            "a resent order waits for the run in progress"
        );
        assert!(running.claim("op.1").is_ok());
        drop(active);
        assert!(running.claim("op.0").is_ok());
    }

    /// The agent's own restart waits for the orders in flight and starts no new one meanwhile.
    /// An agent that was not restarted takes orders again.
    #[tokio::test]
    async fn a_restart_waits_for_running_orders_and_starts_no_new_one() {
        let running = Running::default();
        let import = running.claim("op.database-import.0").unwrap();
        // The agent Tool's own order ended before its swap starts.
        drop(running.claim("op.tool-install.0").unwrap());

        let mut drained = std::pin::pin!(running.drain(Duration::from_secs(1), far()));
        assert!(
            futures::poll!(&mut drained).is_pending(),
            "the restart did not wait for the import"
        );
        assert!(matches!(
            running.claim("op.ping.0"),
            Err(ClaimBusy::Draining)
        ));
        assert!(matches!(
            running.claim("op.database-import.0"),
            Err(ClaimBusy::Running)
        ));

        drop(import);
        assert!(futures::poll!(&mut drained).is_ready());
        assert!(
            matches!(running.claim("op.ping.0"), Err(ClaimBusy::Draining)),
            "an order started between the drain and the restart"
        );

        running.resume();
        assert!(running.claim("op.ping.0").is_ok());
    }

    #[test]
    fn cancellation_fences_queued_orders_and_signals_a_running_order_at_its_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let running = Running::default();
        let cancel = |id: &str| rpc::CancelOrder {
            id: id.into(),
            kind: action::INSTANCE_SETUP.into(),
        };

        assert_eq!(
            running.cancel(&journal, cancel("op.0")).unwrap(),
            rpc::CancelOrderReply::Fenced
        );
        let reopened = Journal::open(dir.path()).unwrap();
        let entry = reopened.get("op.0").unwrap().unwrap();
        assert_eq!(entry.kind, action::INSTANCE_SETUP);
        assert_eq!(
            entry.result.unwrap().into_result().unwrap_err().code(),
            rpc::CANCELLED
        );

        journal.start("op.1", action::INSTANCE_SETUP).unwrap();
        assert_eq!(
            running.cancel(&reopened, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Recovering
        );
        let active = running.claim("op.1").unwrap();
        let _scope = cancellation::scope(Arc::clone(&active.signal));
        cancellation::checkpoint().unwrap();
        assert_eq!(
            running.cancel(&journal, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Signaled
        );
        assert!(journal.get("op.1").unwrap().unwrap().result.is_none());
        let err = cancellation::checkpoint().unwrap_err();
        assert_eq!(err.code(), rpc::CANCELLED);
        let result = ActionResult::failure(Uuid::nil(), err);
        journal
            .put("op.1", action::INSTANCE_SETUP, &result)
            .unwrap();
        drop(active);
        assert_eq!(
            running.cancel(&journal, cancel("op.1")).unwrap(),
            rpc::CancelOrderReply::Finished
        );
        assert_eq!(journal.get("op.1").unwrap().unwrap().result, Some(result));

        std::fs::write(dir.path().join("op.corrupt.json"), b"{bad").unwrap();
        let err = running.cancel(&journal, cancel("op.corrupt")).unwrap_err();
        assert!(err.starts_with("operation.cancel_failed:"), "{err}");
    }

    /// A cancel before an `instance.exec` starts fences it for good; one while it runs signals its exec; and one after
    /// the agent stopped in the middle never makes the command run again.
    #[test]
    fn an_instance_exec_is_fenced_signalled_or_left_interrupted_by_a_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let running = Running::default();
        let kind = action::INSTANCE_EXEC;
        let cancel = |id: &str| {
            let call = rpc::CancelOrder {
                id: id.into(),
                kind: kind.into(),
            };
            running.cancel(&journal, call).unwrap()
        };
        let answered = |id: &str| match journal.recall(id, kind).unwrap() {
            crate::executor::journal::Recall::Answer(result) => result.error_code.unwrap(),
            other => panic!("{id} would run: {other:?}"),
        };

        assert_eq!(cancel("op.0"), rpc::CancelOrderReply::Fenced);
        assert_eq!(answered("op.0"), rpc::CANCELLED);

        journal.start("op.1", kind).unwrap();
        let active = running.claim("op.1").unwrap();
        assert_eq!(cancel("op.1"), rpc::CancelOrderReply::Signaled);
        assert!(active.signal.is_cancelled());
        drop(active);
        assert_eq!(cancel("op.1"), rpc::CancelOrderReply::Recovering);
        assert_eq!(answered("op.1"), "instance.exec_interrupted");
    }

    #[test]
    fn stop_self_runs_only_for_a_succeeded_node_remove() {
        let ok = ActionResult::success(Uuid::nil(), serde_json::json!({"stopping": true}));
        let failed = ActionResult::failure(Uuid::nil(), "node.busy");
        assert!(should_stop_self(action::NODE_REMOVE, &ok));
        assert!(!should_stop_self(action::NODE_REMOVE, &failed));
        assert!(!should_stop_self(action::NODE_SETUP, &ok));
        assert!(!should_stop_self(action::PING, &ok));
    }

    /// A loopback Incus socket that answers each migration websocket upgrade and hands the test
    /// its end of the admitted stream.
    struct FakeIncus {
        _dir: tempfile::TempDir,
        socket: std::path::PathBuf,
        admitted: tokio::sync::mpsc::UnboundedReceiver<tokio::net::UnixStream>,
    }

    impl FakeIncus {
        fn start() -> Self {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("unix.socket");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (tx, admitted) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let mut header = Vec::new();
                    while !header.ends_with(b"\r\n\r\n") {
                        header.push(stream.read_u8().await.unwrap());
                    }
                    stream
                        .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tx.send(stream);
                }
            });
            Self {
                _dir: dir,
                socket,
                admitted,
            }
        }
    }

    type Peer = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

    /// The destination's side of one source relay: both channels admitted and streaming.
    struct Transfer {
        id: Uuid,
        operation: String,
        peers: Vec<Peer>,
        incus: Vec<tokio::net::UnixStream>,
    }

    const CHANNELS: [(&str, &str); 2] = [("control", "fixture-control"), ("fs", "fixture-fs")];

    /// Opens the source relay as an Offer order does, releases that order's claim, and connects
    /// the destination with `secrets` (all channels by default).
    async fn offer(running: &Running, incus: &FakeIncus, id: Uuid) -> (String, String, u16) {
        let offer = running
            .claim(&format!("op.instance-replica-offer.{id}"))
            .unwrap();
        let operation = format!("/1.0/operations/{}", Uuid::new_v4());
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let secrets = CHANNELS
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let (certificate, port) = super::super::instance::test_relay(
            running,
            incus.socket.clone(),
            listener,
            std::net::Ipv4Addr::LOCALHOST,
            id,
            &operation,
            &secrets,
        )
        .unwrap();
        // The Offer order ends here; only the relay thread is left.
        drop(offer);
        (operation, certificate, port)
    }

    /// Connects one channel as the destination does and sends `request` as its upgrade line.
    async fn connect(certificate: &str, port: u16, request: &str) -> std::io::Result<Peer> {
        use rustls::pki_types::{CertificateDer, pem::PemObject as _};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap())
            .unwrap();
        #[expect(deprecated, reason = "Use the same ring provider as the relay")]
        let provider = rustls::crypto::ring::default_provider();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await?;
        let mut stream = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(std::net::Ipv4Addr::LOCALHOST.into(), tcp)
            .await?;
        stream
            .write_all(
                format!("{request}\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
                    .as_bytes(),
            )
            .await?;
        let mut reply = Vec::new();
        while !reply.ends_with(b"\r\n\r\n") {
            reply.push(stream.read_u8().await?);
        }
        if !reply.starts_with(b"HTTP/1.1 101 ") {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        Ok(stream)
    }

    impl Transfer {
        /// A source relay whose Offer order ended and whose destination streams on both channels.
        async fn open(running: &Running, incus: &mut FakeIncus, id: Uuid) -> Self {
            let (operation, certificate, port) = offer(running, incus, id).await;
            let mut peers = Vec::new();
            let mut admitted = Vec::new();
            for (_, secret) in CHANNELS {
                let request = format!("GET {operation}/websocket?secret={secret} HTTP/1.1");
                peers.push(connect(&certificate, port, &request).await.unwrap());
                admitted.push(
                    tokio::time::timeout(Duration::from_secs(10), incus.admitted.recv())
                        .await
                        .expect("the relay admits the stream")
                        .unwrap(),
                );
            }
            Self {
                id,
                operation,
                peers,
                incus: admitted,
            }
        }

        /// Bytes still cross every channel in both directions.
        async fn flows(&mut self) {
            use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

            for (peer, incus) in self.peers.iter_mut().zip(&mut self.incus) {
                let check = async {
                    let mut buf = [0; 5];
                    incus.write_all(b"chunk").await?;
                    peer.read_exact(&mut buf).await?;
                    assert_eq!(&buf, b"chunk");
                    peer.write_all(b"ackno").await?;
                    peer.flush().await?;
                    incus.read_exact(&mut buf).await?;
                    assert_eq!(&buf, b"ackno");
                    std::io::Result::Ok(())
                };
                tokio::time::timeout(Duration::from_secs(10), check)
                    .await
                    .expect("the transfer stalled")
                    .expect("the transfer broke");
            }
        }
    }

    /// The real relay lifecycle against a loopback destination: after the Offer order ended and
    /// both channels were admitted, the agent swap's decision must not launch the installer while
    /// the snapshot still streams.
    #[tokio::test]
    async fn active_replica_relay_prevents_agent_swap() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = crate::executor::tests::ctx();
        let running = Running::default();
        let mut incus = FakeIncus::start();
        let mut transfer = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        transfer.flows().await;

        let installs = Arc::new(AtomicUsize::new(0));
        let token = running.try_begin_swap().unwrap();
        let seen = Arc::clone(&installs);
        let _ = swap_when_drained(
            &running,
            token,
            async {},
            move || {
                seen.fetch_add(1, Ordering::SeqCst);
                true
            },
            || {},
            Duration::from_secs(5),
            SWAP_DRAIN_LIMIT,
            Duration::from_secs(600),
        )
        .await;
        assert_eq!(
            installs.load(Ordering::SeqCst),
            0,
            "the installer launched while a replica relay streamed"
        );
        transfer.flows().await;
        running.resume_swap(token);
        super::super::instance::test_close(&ctx, transfer.id, Some(&transfer.operation)).unwrap();
    }

    /// A drain deadline no test reaches.
    fn far() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(3600)
    }

    /// A prepared swap plan for `node`, its plan file written.
    fn prepared(node: &agent_install::Node) -> (agent_install::swap::Plan, std::path::PathBuf) {
        let plan = agent_install::swap::Plan {
            id: Uuid::new_v4(),
            root: node.runtime.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: node.unit.clone(),
            state: node.state.clone(),
            target_mode: agent_install::runtime::ActivationMode::Versioned,
            previous_mode: agent_install::runtime::ActivationMode::Versioned,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let file = agent_install::plan_path(&node.state, plan.id);
        agent_install::write_json(&file, &plan).unwrap();
        (plan, file)
    }

    /// One swap attempt with a recording installer, the drain limited to `limit` and flushing with
    /// `flush`. Answers the attempt and how many installers launched.
    async fn swap_within(
        running: &Running,
        generation: u64,
        flush: impl Future<Output = ()>,
        limit: Duration,
    ) -> (Swap, usize) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let installs = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&installs);
        let swap = swap_when_drained(
            running,
            generation,
            flush,
            move || {
                seen.fetch_add(1, Ordering::SeqCst);
                true
            },
            || {},
            Duration::from_secs(5),
            limit,
            Duration::from_secs(600),
        )
        .await;
        (swap, installs.load(Ordering::SeqCst))
    }

    /// An undrained swap keeps orders out until its refusal is recorded: `tool.agent_update_busy`
    /// with the expected `busy_reason` and a message naming `ran`, the plan removed. Then the agent takes
    /// orders and background changes again.
    async fn refused_undrained(
        running: &Running,
        generation: u64,
        swap: Swap,
        expected: Option<orbit_proto::BusyReason>,
        ran: &str,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let (plan, file) = prepared(&node);
        let Swap::Undrained(busy, reason) = swap else {
            panic!("expected an undrained refusal, got {swap:?}");
        };
        assert!(reason.starts_with(ran), "{reason}");
        assert!(
            matches!(running.claim("op.ping.0"), Err(ClaimBusy::Draining)),
            "orders were admitted before the refusal was recorded"
        );
        refuse(
            running,
            generation,
            node.clone(),
            plan.clone(),
            busy,
            reason,
        )
        .await;
        assert!(!file.exists(), "the refused plan stayed prepared");
        let record: orbit_proto::InstallRecord = serde_json::from_slice(
            &std::fs::read(agent_install::record_path(&node.state)).unwrap(),
        )
        .unwrap();
        assert_eq!(record.id, plan.id);
        assert_eq!(record.outcome, orbit_proto::InstallOutcome::RolledBack);
        assert_eq!(record.error_code.as_deref(), Some("tool.agent_update_busy"));
        assert_eq!(record.busy_reason, expected);
        assert!(record.error.unwrap().contains(ran));
        drop(running.claim("op.ping.0").expect("orders are taken again"));
        assert!(
            running.hold().is_some(),
            "background changes are taken again"
        );
    }

    /// A long check keeps running while the agent refuses the swap and reopens admission.
    #[tokio::test(start_paused = true)]
    async fn a_running_check_blocks_new_orders_only_for_the_short_swap_grace_period() {
        let running = Running::default();
        let order = running.claim("op.instance.check.0").unwrap();
        let started = tokio::time::Instant::now();
        let generation = running.try_begin_swap().unwrap();
        let (swap, installs) = swap_within(&running, generation, async {}, SWAP_DRAIN_LIMIT).await;
        assert_eq!(installs, 0, "the installer launched over a running order");
        refused_undrained(
            &running,
            generation,
            swap,
            Some(orbit_proto::BusyReason::ActiveOrders),
            "orders still ran: op.instance.check.0 after 3s",
        )
        .await;
        assert_eq!(started.elapsed(), Duration::from_secs(3));
        assert!(
            matches!(
                running.claim("op.instance.check.0"),
                Err(ClaimBusy::Running)
            ),
            "the long order was cut off"
        );
        drop(order);
    }

    /// A flush that stalls past the drain deadline refuses the swap the same way.
    #[tokio::test]
    async fn a_flush_past_the_drain_deadline_refuses_the_swap_and_takes_orders_again() {
        let running = Running::default();
        let generation = running.try_begin_swap().unwrap();
        let (swap, installs) = swap_within(
            &running,
            generation,
            std::future::pending(),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(installs, 0, "the installer launched before the flush");
        refused_undrained(&running, generation, swap, None, "the flush did not end").await;
    }

    /// An order that ends before the drain deadline lets the swap launch the installer.
    #[tokio::test(start_paused = true)]
    async fn an_order_that_ends_before_the_drain_deadline_lets_the_swap_start() {
        let running = Running::default();
        let order = running.claim("op.instance-create.0").unwrap();
        let generation = running.try_begin_swap().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(order);
        });
        let (swap, installs) =
            swap_within(&running, generation, async {}, Duration::from_secs(5)).await;
        assert_eq!(swap, Swap::Started);
        assert_eq!(installs, 1);
        assert!(matches!(
            running.claim("op.ping.0"),
            Err(ClaimBusy::Draining)
        ));
    }

    /// A Linux agent install folder in `dir`, as [`super::super::tools::install_node`] lays it out.
    fn install_node(dir: &std::path::Path) -> agent_install::Node {
        agent_install::Node {
            runtime: dir.join("agent"),
            unit: "orbit-agent.service".into(),
            state: dir.to_owned(),
            swap_unit: "orbit-agent-install".into(),
        }
    }

    /// One whole agent update attempt as [`start_swap`] runs it, with a recording installer: a
    /// prepared plan, the drain and decision, and a busy refusal's record. Asserts the refusal
    /// cleared the prepared swap and reopened the agent.
    async fn update(
        running: &Running,
        node: &agent_install::Node,
        installs: &Arc<std::sync::atomic::AtomicUsize>,
    ) -> Swap {
        let plan = agent_install::swap::Plan {
            id: Uuid::new_v4(),
            root: node.runtime.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: node.unit.clone(),
            state: node.state.clone(),
            target_mode: agent_install::runtime::ActivationMode::Versioned,
            previous_mode: agent_install::runtime::ActivationMode::Versioned,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        let plan_file = agent_install::plan_path(&node.state, plan.id);
        agent_install::write_json(&plan_file, &plan).unwrap();
        let generation = running.try_begin_swap().expect("no swap pending");
        let seen = Arc::clone(installs);
        let fenced = running.clone();
        let swap = swap_when_drained(
            running,
            generation,
            async {},
            move || {
                assert!(
                    fenced.hold_relay().is_none(),
                    "an Offer could open a relay after the decision"
                );
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                true
            },
            || {},
            Duration::from_secs(5),
            SWAP_DRAIN_LIMIT,
            Duration::from_secs(600),
        )
        .await;
        if swap == Swap::Busy {
            assert!(
                matches!(running.claim("op.ping.busy"), Err(ClaimBusy::Draining)),
                "orders were admitted before the refusal was recorded"
            );
            refuse_busy(running, generation, node.clone(), plan.clone()).await;
            assert!(!plan_file.exists(), "the refused plan stayed prepared");
            let record: orbit_proto::InstallRecord = serde_json::from_slice(
                &std::fs::read(agent_install::record_path(&node.state)).unwrap(),
            )
            .unwrap();
            assert_eq!(record.id, plan.id);
            assert_eq!(record.outcome, orbit_proto::InstallOutcome::RolledBack);
            assert_eq!(record.error_code.as_deref(), Some("tool.agent_update_busy"));
            assert_eq!(
                record.busy_reason,
                Some(orbit_proto::BusyReason::ReplicaTransfer)
            );
            drop(running.claim("op.ping.busy").expect("orders stay refused"));
            assert!(running.hold().is_some(), "background changes stay refused");
        }
        swap
    }

    /// Waits, bounded, until no relay thread lives.
    async fn relays_end(running: &Running) {
        tokio::time::timeout(
            Duration::from_secs(10),
            running.until_idle(|state| state.relays == 0),
        )
        .await
        .expect("a relay thread outlived its streams");
    }

    /// Two destinations refresh from this node at once. Each update attempt is refused while
    /// either still streams, without breaking either; one finishing never releases the other,
    /// including across the second's Container Finish and Inner Offer. Once both ended, a fresh
    /// update launches exactly once.
    #[tokio::test]
    async fn a_busy_update_keeps_concurrent_transfers_and_a_fresh_one_launches_after_them() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = crate::executor::tests::ctx();
        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let installs = Arc::new(AtomicUsize::new(0));
        let running = Running::default();
        let mut incus = FakeIncus::start();
        let close = |t: &Transfer| {
            super::super::instance::test_close(&ctx, t.id, Some(&t.operation)).unwrap();
        };

        let mut sabre = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        let mut shark = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        assert_eq!(update(&running, &node, &installs).await, Swap::Busy);
        sabre.flows().await;
        shark.flows().await;

        // Sabre's Finish ends its relay; Shark still streams its container.
        close(&sabre);
        assert_eq!(running.relays_now(), 1);
        assert_eq!(update(&running, &node, &installs).await, Swap::Busy);
        shark.flows().await;

        // Shark's Container Finish, then its Inner Offer for the same generation.
        close(&shark);
        let mut inner = Transfer::open(&running, &mut incus, shark.id).await;
        assert_eq!(update(&running, &node, &installs).await, Swap::Busy);
        inner.flows().await;
        assert_eq!(installs.load(Ordering::SeqCst), 0);

        // The destination finishes the inner snapshot and closes its streams.
        drop(inner);
        relays_end(&running).await;
        assert_eq!(update(&running, &node, &installs).await, Swap::Started);
        assert_eq!(installs.load(Ordering::SeqCst), 1);
        assert!(
            running.try_begin_swap().is_none(),
            "a second update started during the first"
        );
    }

    /// A swap requested while a transfer streams and a long order (a database import) still runs
    /// is refused at once, without waiting for the order: the busy record the heartbeat carries
    /// to the Hub is written while the import runs, well inside the Hub's swap wait.
    #[tokio::test]
    async fn a_swap_during_a_transfer_is_refused_before_a_long_order_ends() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = crate::executor::tests::ctx();
        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let installs = Arc::new(AtomicUsize::new(0));
        let running = Running::default();
        let mut incus = FakeIncus::start();
        let mut transfer = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        let import = running.claim("op.database-import.0").unwrap();

        let swap = tokio::time::timeout(Duration::from_secs(5), update(&running, &node, &installs))
            .await
            .expect("the busy refusal waited for the running import");
        assert_eq!(swap, Swap::Busy);
        assert_eq!(installs.load(Ordering::SeqCst), 0);
        assert!(
            matches!(
                running.claim("op.database-import.0"),
                Err(ClaimBusy::Running)
            ),
            "the import still runs: the refusal did not wait for it"
        );
        transfer.flows().await;
        drop(import);
        super::super::instance::test_close(&ctx, transfer.id, Some(&transfer.operation)).unwrap();
    }

    /// Control: with no transfer, a swap still waits for the long order and then launches. A
    /// relay that an Offer still running at the request opens during the drain still refuses the
    /// swap after the drain.
    #[tokio::test]
    async fn without_a_transfer_a_swap_drains_and_a_relay_opened_meanwhile_refuses_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let installs = Arc::new(AtomicUsize::new(0));
        let running = Running::default();

        let offer = running.claim("op.offer.0").unwrap();
        let mut refused = std::pin::pin!(update(&running, &node, &installs));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut refused)
                .await
                .is_err(),
            "the swap did not wait for the running Offer"
        );
        let relay = running
            .hold_relay()
            .expect("a running Offer still opens its relay during the drain");
        drop(offer);
        let swap = tokio::time::timeout(Duration::from_secs(5), refused)
            .await
            .expect("the drain ended with the Offer");
        assert_eq!(swap, Swap::Busy);
        assert_eq!(installs.load(Ordering::SeqCst), 0);
        drop(relay);

        let import = running.claim("op.database-import.0").unwrap();
        let mut launched = std::pin::pin!(update(&running, &node, &installs));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut launched)
                .await
                .is_err(),
            "the swap did not wait for the running import"
        );
        assert_eq!(installs.load(Ordering::SeqCst), 0);
        drop(import);
        let swap = tokio::time::timeout(Duration::from_secs(5), launched)
            .await
            .expect("the drain ended with the import");
        assert_eq!(swap, Swap::Started);
        assert_eq!(installs.load(Ordering::SeqCst), 1);
    }

    /// With no relay, an update launches as before. Between a Container Finish and the Inner Offer
    /// no relay lives, so a swap may start there; one that did not restart the agent leaves the
    /// next Offer free to open its relay.
    #[tokio::test]
    async fn an_idle_update_launches_and_the_inner_offer_still_runs_after_it() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let ctx = crate::executor::tests::ctx();
        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let installs = Arc::new(AtomicUsize::new(0));
        let running = Running::default();
        let mut incus = FakeIncus::start();

        let container = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        super::super::instance::test_close(&ctx, container.id, Some(&container.operation)).unwrap();
        let generation = running.try_begin_swap().unwrap();
        let seen = Arc::clone(&installs);
        let swap = swap_when_drained(
            &running,
            generation,
            async {},
            move || {
                seen.fetch_add(1, Ordering::SeqCst);
                false
            },
            || {},
            Duration::from_secs(5),
            SWAP_DRAIN_LIMIT,
            Duration::from_secs(600),
        )
        .await;
        assert_eq!(swap, Swap::NotStarted);
        assert_eq!(installs.load(Ordering::SeqCst), 1);
        let mut inner = Transfer::open(&running, &mut incus, container.id).await;
        inner.flows().await;
        super::super::instance::test_close(&ctx, inner.id, None).unwrap();
        assert_eq!(running.relays_now(), 0);

        assert_eq!(update(&running, &node, &installs).await, Swap::Started);
        assert_eq!(installs.load(Ordering::SeqCst), 2);
    }

    /// A relay that ends without a transfer releases its protection: a refused or aborted
    /// admission, a Cleanup that cancels it, and a peer lost mid-stream. A stale refusal never
    /// reopens a newer swap.
    #[tokio::test]
    async fn a_failed_or_cancelled_relay_releases_the_swap_and_a_stale_refusal_reopens_nothing() {
        use tokio::io::AsyncWriteExt as _;

        let ctx = crate::executor::tests::ctx();
        let running = Running::default();
        let mut incus = FakeIncus::start();

        // A wrong secret is refused at admission.
        let (operation, certificate, port) = offer(&running, &incus, Uuid::new_v4()).await;
        assert_eq!(running.relays_now(), 1);
        let request = format!("GET {operation}/websocket?secret=wrong HTTP/1.1");
        assert!(connect(&certificate, port, &request).await.is_err());
        relays_end(&running).await;

        // A destination that connects and leaves before its upgrade aborts the admission.
        let (_, _, port) = offer(&running, &incus, Uuid::new_v4()).await;
        let mut tcp = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        tcp.write_all(b"not tls").await.unwrap();
        drop(tcp);
        relays_end(&running).await;

        // A Cleanup cancels a relay that is still waiting for its destination.
        let id = Uuid::new_v4();
        offer(&running, &incus, id).await;
        super::super::instance::test_close(&ctx, id, None).unwrap();
        assert_eq!(running.relays_now(), 0);

        // A destination lost mid-stream ends the relay.
        let mut lost = Transfer::open(&running, &mut incus, Uuid::new_v4()).await;
        lost.flows().await;
        drop(lost.peers.drain(..));
        drop(lost);
        relays_end(&running).await;

        // A refusal for an older swap leaves the newer one closed.
        let dir = tempfile::tempdir().unwrap();
        let node = install_node(dir.path());
        let newer = running.try_begin_swap().unwrap();
        let plan = agent_install::swap::Plan {
            id: Uuid::new_v4(),
            root: node.runtime.clone(),
            version: "v2".into(),
            previous: "v1".into(),
            unit: node.unit.clone(),
            state: node.state.clone(),
            target_mode: agent_install::runtime::ActivationMode::Versioned,
            previous_mode: agent_install::runtime::ActivationMode::Versioned,
            target_binary_sha256: None,
            previous_binary_sha256: None,
            recovery_version: None,
        };
        refuse_busy(&running, newer.wrapping_sub(1), node, plan).await;
        assert!(matches!(
            running.claim("op.ping.0"),
            Err(ClaimBusy::Draining)
        ));
        assert!(running.resume_swap(newer));
    }
}
