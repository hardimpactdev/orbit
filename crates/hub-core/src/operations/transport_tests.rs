//! Orders on both transports: a real message bus with a node on it, beside the fake agent on NATS.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use chrono::Utc;
use ed25519_dalek::VerifyingKey;
use laravel::Application;
use orbit_bus_client::Client;
use orbit_bus_client::client::Serving;
use orbit_bus_proto::{Refusal, code, fleet, order};
use orbit_proto::rpc::{self, Call as _, CancelOrder, CancelOrderReply};
use orbit_proto::{ActionResult, action, ask};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::*;
use crate::bus::{Bus, fake::Agent};
use crate::live_bus::{LiveBus, identity};
use crate::presence::{self, ConnId, Presence};
use crate::{bus_link, db};

const LIMIT: Duration = Duration::from_secs(20);
const SECRET: &str = "synthetic-hunter2";

fn app() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({"over": "nats"})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// A node whose agent is connected over NATS.
async fn node(state: &AppState, name: &str, address: &str) {
    db::insert_node(name, name, &[], Utc::now()).await.unwrap();
    db::access::set_address(name, Some(address)).await.unwrap();
    db::set_nats_key(name, name).await.unwrap();
    let key = state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &key).await.unwrap();
    presence::test_connect(state, name, ConnId::new("test", 1), Utc::now()).await;
}

async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    let ended = tokio::time::timeout(LIMIT, future).await;
    ended.unwrap_or_else(|_| panic!("{what} takes too long"))
}

async fn until(what: &str, mut reached: impl FnMut() -> bool) {
    within(what, async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

async fn reached_over(state: &AppState, node: &str, transport: Transport) {
    until("the move", || {
        state.presence.transport(node) == Some(transport)
    })
    .await;
}

/// The bus of the fleet, on the node `a`, and the Hub on it.
async fn live_bus(state: &AppState) -> LiveBus {
    node(state, "a", "10.44.0.21").await;
    let mut bus = LiveBus::down(state, "10.44.0.21").await;
    db::set_role("a", orbit_proto::BUS_ROLE, "active", Utc::now())
        .await
        .unwrap();
    bus.start().await;
    laravel::task::spawn(bus_link::follow(state.clone()));
    within("the bus", async {
        while bus_link::usable(state).await.is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    bus
}

/// What a node on the bus did with its orders: a small agent with a journal.
struct Orders {
    node: String,
    hub: VerifyingKey,
    /// Every order that arrived, also again.
    came: Mutex<Vec<order::Order>>,
    /// The orders that ran, once each.
    ran: Mutex<Vec<String>>,
    journal: Mutex<HashMap<String, ActionResult>>,
    cancels: AtomicUsize,
    /// How many calls went unanswered, and whether every one does now.
    unheard: AtomicUsize,
    deaf: AtomicBool,
    /// What the next orders are refused with.
    refusals: Mutex<VecDeque<Refusal>>,
    /// The orders that run go on while this is true.
    held: watch::Sender<bool>,
    /// What every action ends with, instead of a success.
    fails: Mutex<Option<ActionResult>>,
    /// The number of the newest call for an order.
    newest: AtomicUsize,
    /// How many actions ended because the bus cancelled the newest call for them.
    cancelled: AtomicUsize,
}

/// As the agent: a cancelled call ends the action, unless the order came again since.
struct Call<'a>(&'a Orders, usize, bool);

impl Drop for Call<'_> {
    fn drop(&mut self) {
        if self.2 && self.0.newest.load(Ordering::SeqCst) == self.1 {
            self.0.cancelled.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl Orders {
    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }

    async fn order(&self, signed: &[u8]) -> Result<Bytes, Refusal> {
        let now = Utc::now().timestamp();
        let order = order::Order::verify(signed, self.hub.as_bytes(), &self.node, now)?;
        let id = order.order_id.clone();
        self.came.lock().unwrap().push(order);
        if let Some(refusal) = self.refusals.lock().unwrap().pop_front() {
            return Err(refusal);
        }
        let done = self.journal.lock().unwrap().contains_key(&id);
        if !done && !self.ran.lock().unwrap().contains(&id) {
            self.ran.lock().unwrap().push(id.clone());
        }
        let number = self.newest.fetch_add(1, Ordering::SeqCst) + 1;
        let mut call = Call(self, number, true);
        let _ = self.held.subscribe().wait_for(|held| !*held).await;
        call.2 = false;
        let fails = self.fails.lock().unwrap().clone();
        let ends =
            fails.unwrap_or_else(|| ActionResult::success(Uuid::nil(), json!({"over": "bus"})));
        let mut journal = self.journal.lock().unwrap();
        let result = journal.entry(id).or_insert(ends);
        Ok(serde_json::to_vec(result).unwrap().into())
    }

    fn call(&self, request: &rpc::Request) -> Value {
        let read = |field: &str| request.params[field].as_str().unwrap().to_owned();
        let ended = self.journal.lock().unwrap().get(&read("id")).cloned();
        let running = self.ran.lock().unwrap().contains(&read("id"));
        if request.kind == CancelOrder::KIND {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            let reply = match (ended, running) {
                (Some(_), _) => CancelOrderReply::Finished,
                (None, true) => CancelOrderReply::Signaled,
                (None, false) => CancelOrderReply::Fenced,
            };
            if reply != CancelOrderReply::Finished {
                let cancelled = ActionResult::failure(Uuid::nil(), rpc::cancelled());
                self.journal.lock().unwrap().insert(read("id"), cancelled);
                self.held.send_replace(false);
            }
            return json!(rpc::Answer::Ok(reply));
        }
        assert_eq!(request.kind, rpc::OrderOutcome::KIND);
        json!(rpc::Answer::Ok(match (ended, running) {
            (Some(result), _) => rpc::OrderOutcomeReply::Ended(result),
            (None, true) => rpc::OrderOutcomeReply::Running,
            (None, false) => rpc::OrderOutcomeReply::Unknown,
        }))
    }
}

/// A node's agent on the bus. It comes back by itself.
struct OnBus {
    orders: Arc<Orders>,
    _client: Client,
    _serving: [Serving; 2],
}

/// `node` moves to the bus: its agent gets a certificate and serves its orders there.
async fn join(bus: &LiveBus, state: &AppState, node: &str) -> OnBus {
    let client = bus.enroll(state, node).await;
    let id = identity(node).await;
    let orders = Arc::new(Orders {
        node: id.clone(),
        hub: db::hub_key::signing_key().await.unwrap().verifying_key(),
        came: Mutex::default(),
        ran: Mutex::default(),
        journal: Mutex::default(),
        cancels: AtomicUsize::default(),
        unheard: AtomicUsize::default(),
        deaf: AtomicBool::default(),
        refusals: Mutex::default(),
        held: watch::Sender::new(false),
        fails: Mutex::default(),
        newest: AtomicUsize::default(),
        cancelled: AtomicUsize::default(),
    });
    let (takes, answers) = (Arc::clone(&orders), Arc::clone(&orders));
    let serving = [
        within(
            "serving",
            client.serve_calls(&fleet::to_node(&id, fleet::ORDER), move |request| {
                let orders = Arc::clone(&takes);
                async move { orders.order(&request.payload).await }
            }),
        )
        .await
        .unwrap(),
        within(
            "serving",
            client.serve_calls(&fleet::to_node(&id, fleet::RPC), move |request| {
                let orders = Arc::clone(&answers);
                async move {
                    if orders.deaf.load(Ordering::SeqCst) {
                        orders.unheard.fetch_add(1, Ordering::SeqCst);
                        return Err(Refusal::new(code::SERVICE_LOST, "the agent restarts"));
                    }
                    let request = serde_json::from_slice(&request.payload).unwrap();
                    Ok(serde_json::to_vec(&orders.call(&request)).unwrap().into())
                }
            }),
        )
        .await
        .unwrap(),
    ];
    reached_over(state, node, Transport::Bus).await;
    OnBus {
        orders,
        _client: client,
        _serving: serving,
    }
}

/// The first `ping` of a new Operation on `node`.
async fn new_order(node: &str) -> String {
    let op = record(node, kind::ACTION, json!({})).await.unwrap();
    first_order_id(op.id, action::PING)
}

async fn ping(state: &AppState, node: &str, id: &str) -> JobResult {
    let params = json!({"password": SECRET});
    send_order(state, node, action::PING, params, id.to_owned()).await
}

/// The ids of the orders and calls that came over NATS.
fn over_nats(state: &AppState) -> Vec<String> {
    let wire = state.bus.agent().unwrap().wire_orders();
    wire.into_iter().map(|sent| sent.order.id).collect()
}

/// The Hub after a restart, which has not found the bus yet: only NATS has the node.
async fn restarted(state: &AppState, node: &str) -> AppState {
    let state = AppState {
        presence: Presence::default(),
        locks: Default::default(),
        operation_runs: Default::default(),
        ..state.clone()
    };
    presence::test_connect(&state, node, ConnId::new("test", 1), Utc::now()).await;
    assert_eq!(state.presence.transport(node), Some(Transport::Nats));
    state
}

#[laravel::test(app = app)]
async fn a_node_gets_its_orders_signed_on_the_bus_or_else_sealed_on_nats(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let bus = live_bus(state).await;
    node(state, "still", "10.44.0.22").await;
    node(state, "moved", "10.44.0.23").await;
    // It is on NATS too, and the bus has precedence.
    let moved = join(&bus, state, "moved").await;

    let id = new_order("still").await;
    let sent = within("the order", ping(state, "still", &id)).await;
    assert_eq!(sent.unwrap(), json!({"over": "nats"}));
    let agent = state.bus.agent().unwrap();
    let wire = agent.wire_orders();
    assert_eq!(wire.len(), 1);
    assert_eq!((&wire[0].node, &wire[0].order.id), (&"still".into(), &id));
    assert!(!format!("{wire:?}").contains(SECRET), "it is sealed");
    assert_eq!(agent.runs()[0].params, json!({"password": SECRET}));

    // As long as an order takes: this one gets two hours.
    let kind = action::PROVIDER_TEMPLATE_REFRESH;
    assert_eq!(action_timeout(kind), Duration::from_hours(2));
    let long = format!("{}-long", new_order("moved").await);
    let params = json!({"password": SECRET});
    let began = Utc::now().timestamp();
    let sent = send_order(state, "moved", kind, params.clone(), long.clone());
    let sent = within("the order", sent).await;
    assert_eq!(sent.unwrap(), json!({"over": "bus"}));
    assert_eq!(moved.orders.ran(), [long]);
    let id_of_moved = identity("moved").await;
    {
        let came = moved.orders.came.lock().unwrap();
        assert_eq!(
            (came[0].kind.as_str(), came[0].node.as_str()),
            (kind, &*id_of_moved)
        );
        assert!((0..60).contains(&(came[0].expires_at - began - 2 * 60 * 60)));
        let read: Value = serde_json::from_slice(&came[0].params).unwrap();
        assert_eq!(read, params);
    }
    assert_eq!(over_nats(state), [id], "nothing of it went over NATS");
}

/// The node is on both transports, and then on one of them. Whoever asks for the order again, at once or after a restart of the
/// Hub, asks where it went first.
#[laravel::test(app = app)]
async fn an_order_keeps_its_transport_when_its_node_moves(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let mut bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let agent = state.bus.agent().unwrap();

    // One that waits on NATS while the node moves to the bus.
    let first = new_order("n1").await;
    agent.hold(true);
    let mut waits = Box::pin(ping(state, "n1", &first));
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut waits)
            .await
            .is_err()
    );
    let n1 = join(&bus, state, "n1").await;
    drop(waits);
    agent.hold(false);
    let again = within("the order", ping(state, "n1", &first)).await;
    assert_eq!(again.unwrap(), json!({"over": "nats"}));
    let outcome = CancelOrder {
        id: first.clone(),
        kind: action::PING.into(),
    };
    let _ = cancel_order(state, "n1", &outcome, LIMIT, Duration::ZERO).await;
    assert_eq!(agent.resent(), std::slice::from_ref(&first));
    assert_eq!(n1.orders.cancels.load(Ordering::SeqCst), 0);
    assert!(n1.orders.came.lock().unwrap().is_empty());
    let on_nats = over_nats(state).len();

    // One that runs on the bus while the bus goes down.
    let second = new_order("n1").await;
    n1.orders.held.send_replace(true);
    let restarted = {
        let mut waits = Box::pin(ping(state, "n1", &second));
        tokio::select! {
            ended = &mut waits => panic!("{ended:?}"),
            () = until("the order", || !n1.orders.ran().is_empty()) => {}
        }
        bus.stop().await;
        reached_over(state, "n1", Transport::Nats).await;
        restarted(state, "n1").await
    };
    let retries = futures::future::join_all([
        ping(state, "n1", &second),
        ping(state, "n1", &second),
        ping(&restarted, "n1", &second),
    ]);
    let recovers = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            over_nats(state).len(),
            on_nats,
            "NATS has the node, and gets none"
        );
        // A new order takes the transport there is.
        let third = new_order("n1").await;
        let sent = ping(state, "n1", &third).await;
        assert_eq!(sent.unwrap(), json!({"over": "nats"}));
        bus.start().await;
        n1.orders.held.send_replace(false);
    };
    let (results, ()) = within("the retries", async { tokio::join!(retries, recovers) }).await;
    for result in results {
        assert_eq!(result.unwrap(), json!({"over": "bus"}));
    }
    let once = std::slice::from_ref(&second);
    assert_eq!(n1.orders.ran(), once, "it ran once");
    assert!(!over_nats(state).contains(&second));

    // Whoever only asks what became of it asks there as well.
    let waited = wait_order_receipt(&restarted, "n1", &second, LIMIT).await;
    assert_eq!(waited.unwrap().output, json!({"over": "bus"}));
    let recalled = recall_order_journal(&restarted, "n1", action::PING, &second, LIMIT).await;
    assert_eq!(recalled.unwrap().output, json!({"over": "bus"}));
    assert!(!over_nats(state).contains(&second));
}

/// The bus does not carry what decides about its own life, and nothing at all once the records name none.
#[laravel::test(app = app)]
async fn an_order_about_the_bus_goes_beside_it(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    for (name, address) in [("holder", "10.44.0.21"), ("other", "10.44.0.22")] {
        node(state, name, address).await;
        presence::test_bus(state, name, Some(1)).await;
    }
    let to = async |node: &str, kind: &str, params: Value| {
        let chosen = choose(state, node, bus_work(kind, &params)).await;
        chosen.unwrap().unwrap()
    };
    let bus = || json!({"role": "bus", "purge": false});
    assert_eq!(
        to("holder", action::PING, json!({})).await,
        Transport::Nats,
        "nobody runs a bus"
    );
    // Also while the role is on its way out, or did not start.
    for (status, others) in [
        ("active", Transport::Bus),
        ("removing", Transport::Nats),
        ("failed", Transport::Nats),
    ] {
        db::set_role("holder", "bus", status, Utc::now())
            .await
            .unwrap();
        for (kind, params) in [
            (action::ROLE_REMOVE, bus()),
            (action::ROLE_ADD, bus()),
            (action::NODE_CONVERGE, json!({"roles": ["database", "bus"]})),
        ] {
            assert_eq!(
                to("holder", kind, params.clone()).await,
                Transport::Nats,
                "{kind}"
            );
            assert_eq!(to("other", kind, params).await, others, "{kind}");
        }
        for (kind, params) in [
            (action::ROLE_REMOVE, json!({"role": "database"})),
            (action::NODE_CONVERGE, json!({"roles": ["database"]})),
        ] {
            assert_eq!(to("holder", kind, params).await, others, "{kind} {status}");
        }
    }
}

/// The bus is gone for good while NATS has the node.
#[laravel::test(app = app)]
async fn an_order_fails_on_its_transport_when_the_node_is_not_reached_there(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    node(state, "n1", "10.44.0.22").await;
    // The records name a bus, and nobody runs it.
    node(state, "a", "10.44.0.21").await;
    db::set_role("a", orbit_proto::BUS_ROLE, "active", Utc::now())
        .await
        .unwrap();
    presence::test_bus(state, "n1", Some(1)).await;
    let id = new_order("n1").await;
    let sends = async {
        let began = tokio::time::Instant::now();
        (ping(state, "n1", &id).await, began.elapsed())
    };
    let time_flies = async {
        while saved(&id).await.is_none() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        presence::test_bus(state, "n1", None).await;
        // Nothing but the order waits from here on.
        tokio::time::sleep(Duration::from_millis(50)).await;
        tokio::time::pause();
    };
    let ((sent, waited), ()) = tokio::join!(sends, time_flies);
    tokio::time::resume();
    let error = sent.unwrap_err();
    assert_eq!(error.code(), "operation.timed_out");
    assert!(
        error.message().contains("message bus") && error.message().contains("bus.unavailable"),
        "{error}"
    );
    assert!(!error.to_string().contains(SECRET));
    assert!(
        waited >= ACTION_TIMEOUT && waited < ACTION_TIMEOUT * 2,
        "{waited:?}"
    );

    let short = Duration::from_millis(100);
    let error = wait_order_receipt(state, "n1", &id, short).await;
    assert_eq!(error.unwrap_err().code(), "operation.timed_out");
    let cancel = CancelOrder {
        id: id.clone(),
        kind: action::PING.into(),
    };
    let error = cancel_order(state, "n1", &cancel, short, short).await;
    let error = error.unwrap_err();
    assert!(error.contains("bus.unavailable"), "{error}");
    assert_eq!(saved(&id).await.as_deref(), Some("bus"));
    assert!(over_nats(state).is_empty(), "NATS had the node all along");
}

async fn saved(id: &str) -> Option<String> {
    db::sql("SELECT transport FROM order_transports WHERE order_id = ?1")
        .unwrap()
        .bind(id)
        .scalar::<String>()
        .await
        .unwrap()
}

/// The Hub stopped with an Operation of each age under way. The job that goes on sends the same orders again.
#[laravel::test(app = app)]
async fn a_restarted_hub_sends_each_order_where_it_went_before(app: Application) {
    fn resumable(state: &AppState, op: &Operation) -> Option<Resumed> {
        let (state, node) = (state.clone(), op.node.clone());
        let job = async move { send_action(&state, &node, action::PING, json!({})).await };
        Some(Resumed::from(Box::pin(job) as Job))
    }
    let state = &(*crate::testing::state(&app).await).clone();
    let bus = live_bus(state).await;
    let mut expected = Vec::new();
    for (name, address) in [("old", "10.44.0.22"), ("new", "10.44.0.23")] {
        node(state, name, address).await;
        let op = record(name, kind::NODE_CONVERGE, json!({})).await.unwrap();
        let id = first_order_id(op.id, action::PING);
        if name == "old" {
            // Sent by a Hub from before the transports were saved.
            ping(state, name, &id).await.unwrap();
            for forget in [
                "DELETE FROM order_transports",
                "UPDATE operations SET orders_pinned = 0",
            ] {
                db::sql(forget).unwrap().statement().await.unwrap();
            }
        }
        let on_bus = join(&bus, state, name).await;
        if name == "new" {
            ping(state, name, &id).await.unwrap();
        }
        expected.push((op.id, id, on_bus));
    }
    let [(old, old_id, old_bus), (new, new_id, new_bus)] =
        <[_; 2]>::try_from(expected).ok().unwrap();

    // One order each came before. NATS alone has the new one's node now, and the bus has the old one's.
    let hub = restarted(state, "new").await;
    presence::test_bus(&hub, "old", Some(1)).await;
    resume(&hub, resumable).await.unwrap();
    for (op, over) in [(old, "nats"), (new, "bus")] {
        let ended = within("the job", wait_settled(&hub, op, LIMIT)).await;
        let ended = ended.unwrap();
        assert_eq!(ended.status, Status::Succeeded, "{ended:?}");
        assert_eq!(ended.result.unwrap(), json!({"over": over}));
    }
    assert_eq!(over_nats(state), [old_id.clone(), old_id]);
    assert!(old_bus.orders.came.lock().unwrap().is_empty());
    assert_eq!(new_bus.orders.ran(), [new_id]);
    assert_eq!(new_bus.orders.came.lock().unwrap().len(), 2);
}

/// Starts an Operation that sends one `ping` to `node`, and answers it with the order's id. `reached` decides the transport.
async fn job(state: &AppState, node: &str, reached: Transport) -> (Uuid, String) {
    let op = record(node, kind::ACTION, json!({})).await.unwrap();
    let id = first_order_id(op.id, action::PING);
    let pinned = db::order_transports::pin(&id, node, Some(reached)).await;
    assert_eq!(pinned.unwrap(), reached);
    let (operation, to) = (op.id, node.to_owned());
    run(state, op, move |s| async move {
        send_action(&s, &to, action::PING, json!({"password": SECRET})).await
    });
    (operation, id)
}

#[laravel::test(app = app)]
async fn a_cancel_goes_where_the_order_went(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let mut bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    let cancelled = async |operation| {
        let ended = within("the job", wait_settled(state, operation, LIMIT)).await;
        let ended = ended.unwrap();
        assert_eq!(
            ended.error_code.as_deref(),
            Some(rpc::CANCELLED),
            "{ended:?}"
        );
    };

    // The order runs: the node stops it, and its own result says so.
    n1.orders.held.send_replace(true);
    let (operation, running) = job(state, "n1", Transport::Bus).await;
    until("the order", || !n1.orders.ran().is_empty()).await;
    assert!(state.operation_runs.request(operation));
    cancelled(operation).await;
    assert_eq!(n1.orders.ran(), std::slice::from_ref(&running));
    assert_eq!(n1.orders.cancels.load(Ordering::SeqCst), 1);

    // The bus is away, so the order waits, and is cancelled. Once the bus is back the node hears of the cancellation first, and
    // never of the order.
    bus.stop().await;
    reached_over(state, "n1", Transport::Nats).await;
    let (operation, waiting) = job(state, "n1", Transport::Bus).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(state.operation_runs.request(operation));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let open = db::get_operation(operation).await.unwrap().unwrap();
    assert!(open.status.is_open(), "nobody knows yet: {open:?}");
    // The node takes orders again before it answers the cancellation. That is time enough to send the order again.
    n1.orders.deaf.store(true, Ordering::SeqCst);
    bus.start().await;
    until("the cancellation", || {
        n1.orders.unheard.load(Ordering::SeqCst) >= 2
    })
    .await;
    n1.orders.deaf.store(false, Ordering::SeqCst);
    cancelled(operation).await;
    assert_eq!(n1.orders.ran(), [running]);
    let came = n1.orders.came.lock().unwrap().clone();
    assert!(came.iter().all(|order| order.order_id != waiting));
    assert!(over_nats(state).is_empty());

    // One on NATS is cancelled there, although the bus has the node.
    reached_over(state, "n1", Transport::Bus).await;
    let cancels = n1.orders.cancels.load(Ordering::SeqCst);
    let agent = state.bus.agent().unwrap();
    agent.hold(true);
    let (operation, _) = job(state, "n1", Transport::Nats).await;
    until("the order", || agent.pending_count() == 1).await;
    assert!(state.operation_runs.request(operation));
    until("the cancel", || {
        let runs = agent.runs();
        runs.iter().any(|run| run.kind == CancelOrder::KIND)
    })
    .await;
    state.bus.release_held();
    let ended = within("the job", wait_settled(state, operation, LIMIT)).await;
    assert!(!ended.unwrap().status.is_open());
    assert_eq!(n1.orders.cancels.load(Ordering::SeqCst), cancels);
}

async fn unfinished(node: &str) -> u64 {
    let count = db::order_transports::unfinished_on(node, Utc::now()).await;
    count.unwrap()
}

/// Waits until the records count `count` unfinished orders on `node`.
async fn settles(node: &str, count: u64) {
    within("settling", async {
        while unfinished(node).await != count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// An order whose job is gone still runs on its node. The records say so until the node says that it ended, and nobody but the
/// Hub asks.
#[laravel::test(app = app)]
async fn an_order_nobody_waits_for_is_unfinished_until_its_node_ends_it(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let mut bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    let id = new_order("n1").await;
    within("the order", ping(state, "n1", &id)).await.unwrap();
    assert_eq!(unfinished("n1").await, 0, "its result arrived");

    n1.orders.held.send_replace(true);
    // One of an Operation, and one as the firewall catch-up sends them, which has none.
    let id = new_order("n1").await;
    let lone = format!("firewall-{}", Uuid::new_v4());
    let mut waits =
        Box::pin(async { tokio::join!(ping(state, "n1", &id), ping(state, "n1", &lone)) });
    tokio::select! {
        ended = &mut waits => panic!("{ended:?}"),
        () = until("the orders", || n1.orders.ran().len() == 3) => {}
    }
    assert_eq!(unfinished("n1").await, 2);
    drop(waits);
    let op = id.split_once('.').unwrap().0;
    db::sql("UPDATE operations SET status = 'failed' WHERE id = ?1")
        .unwrap()
        .bind(op)
        .statement()
        .await
        .unwrap();
    // The Hub is away for a moment and asks again, and the orders still run.
    bus.stop().await;
    reached_over(state, "n1", Transport::Nats).await;
    assert_eq!(unfinished("n1").await, 2, "the Hub cannot know");
    bus.start().await;
    reached_over(state, "n1", Transport::Bus).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(unfinished("n1").await, 2);
    n1.orders.held.send_replace(false);
    settles("n1", 0).await;
    assert_eq!(n1.orders.ran().len(), 3);
    assert_eq!(over_nats(state), Vec::<String>::new());
}

/// An order takes longer than one call may. The Hub calls again in time, and no call that it left ends the action.
#[laravel::test(app = app)]
async fn an_order_outlives_its_calls(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    state.bus_link.limit_calls(bus_orders::Calls {
        longest: Duration::from_millis(1500),
        renew: Duration::from_millis(500),
    });
    n1.orders.held.send_replace(true);
    let id = new_order("n1").await;
    let ends = async {
        // Longer than the first two calls could stay open.
        tokio::time::sleep(Duration::from_millis(2700)).await;
        n1.orders.held.send_replace(false);
    };
    let sent = async { tokio::join!(ping(state, "n1", &id), ends).0 };
    let sent = within("the order", sent).await;
    assert_eq!(sent.unwrap(), json!({"over": "bus"}));
    assert_eq!(n1.orders.ran(), [id]);
    assert!(n1.orders.came.lock().unwrap().len() >= 5);
    assert_eq!(n1.orders.cancelled.load(Ordering::SeqCst), 0);
}

const REMOVE: &str = action::NODE_REMOVE;

/// What a node does once the Hub said that it stored the receipt of a `node.remove`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leaves {
    /// It takes its time to answer the order.
    Answering,
    /// It is gone at once.
    Silent,
    /// Its connection stays, and no answer comes.
    Hanging,
}

/// A node on the bus that removes itself. It stores the receipt as the agent does, and `true` comes once it answered the order.
async fn removes_itself(
    bus: &LiveBus,
    state: &AppState,
    node: &str,
    leaves: Leaves,
) -> (watch::Receiver<bool>, Client, Serving) {
    let client = bus.join(state, node).await;
    let (id, hub) = (
        identity(node).await,
        db::hub_key::signing_key().await.unwrap(),
    );
    let (answers, answered) = watch::channel(false);
    let (agent, answers) = (client.clone(), Arc::new(answers));
    let (orders, receipts) = (
        fleet::to_node(&id, fleet::ORDER),
        fleet::to_hub(ask::RECEIPT, &id),
    );
    let serving = client.serve_calls(&orders, move |request| {
        let (agent, answers) = (agent.clone(), Arc::clone(&answers));
        let (id, receipts) = (id.clone(), receipts.clone());
        let hub = hub.verifying_key();
        async move {
            let now = Utc::now().timestamp();
            let order = order::Order::verify(&request.payload, hub.as_bytes(), &id, now)?;
            let receipt = receipt(&order.order_id, removed());
            let stored = agent.call(&receipts, receipt.into(), LIMIT);
            assert_eq!(stored.await.unwrap(), "null");
            match leaves {
                Leaves::Answering => tokio::time::sleep(Duration::from_millis(500)).await,
                Leaves::Silent => agent.close().await,
                Leaves::Hanging => {}
            }
            if leaves != Leaves::Answering {
                std::future::pending::<()>().await;
            }
            answers.send_replace(true);
            Ok(serde_json::to_vec(&removed()).unwrap().into())
        }
    });
    let serving = serving.await.unwrap();
    (answered, client, serving)
}

/// What a `node.remove` that worked says.
fn removed() -> ActionResult {
    ActionResult::success(
        Uuid::from_u128(7),
        json!({"unit": "orbit-agent", "note": SECRET}),
    )
}

fn receipt(order: &str, result: ActionResult) -> Vec<u8> {
    let order = order.to_owned();
    serde_json::to_vec(&orbit_proto::Receipt { order, result }).unwrap()
}

/// The first `node.remove` of a new Operation on `node`, which claimed it.
async fn new_removal(node: &str) -> String {
    let refused = db::node_removal::claim(node, false, Utc::now()).await;
    assert_eq!(refused.unwrap(), None);
    let op = record(node, kind::NODE_REMOVE, json!({})).await.unwrap();
    first_order_id(op.id, REMOVE)
}

async fn remove(state: &AppState, node: &str, id: &str) -> JobResult {
    let params = json!({"password": SECRET});
    send_order(state, node, REMOVE, params, id.to_owned()).await
}

/// A `node.remove` ends when its receipt is stored. As long as the node may still answer, the Hub gives it a moment, so that it knows
/// that before anybody takes its credentials away. One that left or hangs holds nothing up.
#[laravel::test(app = app)]
async fn a_removal_ends_with_its_receipt_once_the_node_could_hear_that(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    bus_orders::answer_nodes(state);
    let bus = live_bus(state).await;
    let removals = [Leaves::Answering, Leaves::Silent, Leaves::Hanging].map(async |leaves| {
        let name = format!("{leaves:?}").to_lowercase();
        node(state, &name, &format!("10.44.0.3{}", leaves as u8)).await;
        let (answered, _client, _serving) = removes_itself(&bus, state, &name, leaves).await;
        let id = new_removal(&name).await;
        let sends = async {
            let ended = within("the removal", remove(state, &name, &id)).await;
            (ended, tokio::time::Instant::now())
        };
        let stores = async {
            within("the receipt", async {
                while db::order_transports::receipt(&id, &name)
                    .await
                    .unwrap()
                    .is_none()
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            tokio::time::Instant::now()
        };
        let ((ended, at), stored) = tokio::join!(sends, stores);
        assert_eq!(ended.unwrap(), removed().output, "{leaves:?}");
        assert_eq!(unfinished(&name).await, 0);
        assert_eq!(*answered.borrow(), leaves == Leaves::Answering);
        (leaves, at - stored)
    });
    for (leaves, took) in futures::future::join_all(removals).await {
        let patience = Duration::from_millis(1900);
        assert_eq!(
            took >= patience,
            leaves == Leaves::Hanging,
            "{leaves:?}: {took:?}"
        );
        assert!(took < Duration::from_secs(6), "{leaves:?}: {took:?}");
    }
    assert!(over_nats(state).is_empty());
}

/// The Hub starts again, and nobody is there but its records: neither transport has the node, and nobody runs the bus.
#[laravel::test(app = app)]
async fn after_a_restart_the_records_alone_answer_for_an_order_with_a_receipt(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    bus_orders::answer_nodes(state);
    node(state, "n1", "10.44.0.22").await;
    let id = new_removal("n1").await;
    let bus = db::order_transports::pin(&id, "n1", Some(Transport::Bus));
    assert_eq!(bus.await.unwrap(), Transport::Bus);
    let until = Utc::now() + Duration::from_secs(300);
    let held = db::order_transports::begin(&id, "n1", REMOVE, until, true);
    assert!(held.await.unwrap());
    assert_eq!(unfinished("n1").await, 1);
    let stored = state
        .asks
        .test_ask(ask::RECEIPT, "n1", receipt(&id, removed()));
    stored.await.unwrap();

    let hub = &AppState {
        presence: Presence::default(),
        bus_link: Arc::new(bus_link::Link::default()),
        locks: Default::default(),
        operation_runs: Default::default(),
        ..state.clone()
    };
    assert_eq!(hub.presence.transport("n1"), None);
    assert!(!hub.bus_link.connected());
    let call = CancelOrder {
        id: id.clone(),
        kind: REMOVE.into(),
    };
    let link = &hub.bus_link;
    let answers = async {
        assert_eq!(remove(hub, "n1", &id).await.unwrap(), removed().output);
        assert_eq!(
            unfinished("n1").await,
            0,
            "sending it again changes nothing"
        );
        let recalled = recall_order_journal(hub, "n1", REMOVE, &id, LIMIT).await;
        assert_eq!(recalled.unwrap(), removed());
        let waited = wait_order_receipt(hub, "n1", &id, LIMIT).await;
        assert_eq!(waited.unwrap(), removed());
        let cancelled = cancel_order(hub, "n1", &call, LIMIT, LIMIT).await;
        assert_eq!(cancelled.unwrap(), CancelOrderReply::Finished);
        let give_up = tokio::time::Instant::now() + LIMIT;
        let stopped = bus_orders::stop(link, "n1", &call, LIMIT, give_up).await;
        assert_eq!(stopped.unwrap(), bus_orders::Stopped::Ended);
    };
    let soon = Duration::from_secs(5);
    tokio::time::timeout(soon, answers)
        .await
        .expect("nobody is asked");
    assert_eq!(unfinished("n1").await, 0);

    // A Hub from before the receipts sent it again in between.
    db::sql("UPDATE order_transports SET unfinished_until = ?1")
        .unwrap()
        .bind(until.timestamp())
        .statement()
        .await
        .unwrap();
    assert_eq!(unfinished("n1").await, 1);
    tokio::select! {
        () = bus_orders::settle(hub) => {}
        () = settles("n1", 0) => {}
    }
    assert!(over_nats(hub).is_empty());
}

/// The node says that its `node.remove` worked, to whoever asks or cancels it, before the Hub has the receipt. That ends nothing: the
/// node stays until the Hub took the receipt, so the removal under way still waits for that.
#[laravel::test(app = app)]
async fn a_removal_waits_for_its_receipt_whatever_its_journal_says(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    bus_orders::answer_nodes(state);
    let bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    n1.orders.held.send_replace(true);
    let id = new_removal("n1").await;
    let mut sends = Box::pin(remove(state, "n1", &id));
    tokio::select! {
        ended = &mut sends => panic!("{ended:?}"),
        () = until("the order", || !n1.orders.ran().is_empty()) => {}
    }
    n1.orders
        .journal
        .lock()
        .unwrap()
        .insert(id.clone(), removed());
    let call = CancelOrder {
        id: id.clone(),
        kind: REMOVE.into(),
    };
    let give_up = tokio::time::Instant::now() + LIMIT;
    let cancelled = cancel_order(state, "n1", &call, LIMIT, LIMIT).await;
    assert_eq!(cancelled.unwrap(), CancelOrderReply::Finished);
    assert_eq!(unfinished("n1").await, 1, "after a cancellation");
    let stopped = bus_orders::stop(&state.bus_link, "n1", &call, LIMIT, give_up).await;
    assert_eq!(stopped.unwrap(), bus_orders::Stopped::Ended);
    assert_eq!(unfinished("n1").await, 1, "after a stop");
    let recalled = recall_order_journal(state, "n1", REMOVE, &id, LIMIT).await;
    assert_eq!(recalled.unwrap(), removed());
    assert_eq!(unfinished("n1").await, 1, "after a recall");

    let offered = state
        .asks
        .test_ask(ask::RECEIPT, "n1", receipt(&id, removed()));
    offered.await.unwrap();
    let ended = within("the removal", sends).await;
    assert_eq!(ended.unwrap(), removed().output);
    assert_eq!(unfinished("n1").await, 0);
}

/// A receipt that the records cannot take is not confirmed and wakes nobody. The node offers it again.
#[laravel::test(app = app)]
async fn a_receipt_that_cannot_be_written_confirms_and_ends_nothing(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    bus_orders::answer_nodes(state);
    let bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    n1.orders.held.send_replace(true);
    let id = new_removal("n1").await;
    let mut sends = Box::pin(remove(state, "n1", &id));
    tokio::select! {
        ended = &mut sends => panic!("{ended:?}"),
        () = until("the order", || !n1.orders.ran().is_empty()) => {}
    }
    let mut news = state.bus_link.receipts();
    news.borrow_and_update();
    let statement = async |text| db::sql(text).unwrap().statement().await.unwrap();
    statement(
        "CREATE TRIGGER full BEFORE UPDATE ON order_transports WHEN NEW.receipt IS NOT NULL
         BEGIN SELECT RAISE(ABORT, 'synthetic: the disk is full'); END",
    )
    .await;
    let offer = async || {
        let offered = state
            .asks
            .test_ask(ask::RECEIPT, "n1", receipt(&id, removed()));
        offered.await.map_err(|refusal| {
            assert!(!format!("{refusal:?}").contains("synthetic"), "{refusal}");
            refusal.code
        })
    };
    for _ in 0..2 {
        assert_eq!(offer().await.unwrap_err(), crate::asks::FAILED);
    }
    let early = tokio::time::timeout(Duration::from_millis(500), &mut sends).await;
    assert!(early.is_err(), "{early:?}");
    assert!(!news.has_changed().unwrap());
    assert_eq!(
        db::order_transports::receipt(&id, "n1").await.unwrap(),
        None
    );
    assert_eq!(unfinished("n1").await, 1);

    statement("DROP TRIGGER full").await;
    offer().await.unwrap();
    assert!(news.has_changed().unwrap());
    let ended = within("the removal", sends).await;
    assert_eq!(ended.unwrap(), removed().output);
    assert_eq!(unfinished("n1").await, 0);
}

/// A node stores only the first receipt of an order that it got over the bus and that ends its agent. It learns nothing about any other
/// order, and nothing repeats what it sent.
#[laravel::test(app = app)]
async fn a_receipt_counts_only_from_the_node_that_got_the_order_to_leave(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    bus_orders::answer_nodes(state);
    for (name, address) in [("n1", "10.44.0.22"), ("n2", "10.44.0.23")] {
        node(state, name, address).await;
    }
    let sent = async |id: String, kind: &str, transport: Transport| {
        let pinned = db::order_transports::pin(&id, "n1", Some(transport)).await;
        if pinned.unwrap() == Transport::Bus {
            let until = Utc::now() + Duration::from_secs(300);
            let begun = db::order_transports::begin(&id, "n1", kind, until, true).await;
            begun.unwrap();
        }
        id
    };
    let id = sent(new_removal("n1").await, REMOVE, Transport::Bus).await;
    let on_nats = sent(new_removal("n1").await, REMOVE, Transport::Nats).await;
    let ping = sent(new_order("n1").await, action::PING, Transport::Bus).await;
    let unknown = new_removal("n1").await;
    let records = async || {
        let rows = db::sql(
            "SELECT json_group_array(json_array(order_id, kind, unfinished_until, receipt)) FROM order_transports",
        );
        rows.unwrap().scalar::<String>().await.unwrap().unwrap()
    };
    let offer = async |node: &str, payload: Vec<u8>| {
        let offered = state.asks.test_ask(ask::RECEIPT, node, payload).await;
        offered.map(drop).map_err(|refusal| {
            assert!(!format!("{refusal:?}").contains(SECRET), "{refusal}");
            (refusal.code, refusal.message)
        })
    };
    let code = |offered: Result<(), (String, String)>| offered.unwrap_err().0;
    let failed = ActionResult::failure(Uuid::nil(), JobError::coded("node.busy", SECRET));
    let other = ActionResult::success(Uuid::nil(), json!({"note": SECRET}));

    let before = records().await;
    let mut news = state.bus_link.receipts();
    news.borrow_and_update();
    for malformed in [
        SECRET.as_bytes().to_vec(),
        format!("{{\"order\": \"{id}\", \"result\": \"{SECRET}\"}}").into(),
        receipt(&format!("../{SECRET}"), removed()),
        receipt("", removed()),
    ] {
        assert_eq!(code(offer("n1", malformed).await), ask::INVALID);
    }
    let nobodys = offer("n1", receipt(&unknown, removed())).await;
    assert_eq!(nobodys.as_ref().unwrap_err().0, ask::DENIED);
    for (node, order, result) in [
        ("n2", &id, removed()),
        ("n1", &on_nats, removed()),
        ("n1", &ping, removed()),
        ("n1", &id, failed.clone()),
    ] {
        let denied = offer(node, receipt(order, result)).await;
        assert_eq!(denied, nobodys, "it says no more than for an unknown one");
    }
    assert_eq!(records().await, before);
    assert!(!news.has_changed().unwrap());

    offer("n1", receipt(&id, removed())).await.unwrap();
    let after = records().await;
    assert_ne!(after, before);
    offer("n1", receipt(&id, removed())).await.unwrap();
    for result in [other, failed] {
        assert_eq!(code(offer("n1", receipt(&id, result)).await), ask::DENIED);
    }
    assert_eq!(
        code(offer("n2", receipt(&id, removed())).await),
        ask::DENIED
    );
    assert_eq!(records().await, after);
    let stored = db::order_transports::receipt(&id, "n1").await;
    assert_eq!(stored.unwrap(), Some(removed()));
    assert_eq!(unfinished("n1").await, 1, "the ping");
}

/// Whatever goes wrong with an order, neither the log nor the error shows what it holds, even when the node says it back.
/// The log is the whole process's, so the test runs again as the only one of a process of its own.
#[laravel::test(app = app)]
async fn no_log_or_error_shows_an_orders_parameters(app: Application) {
    const CHILD: &str = "ORBIT_TEST_ORDER_LOG_CHILD";
    const TEST: &str = "operations::transport_tests::no_log_or_error_shows_an_orders_parameters";
    if std::env::var_os(CHILD).is_none() {
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .await
            .unwrap();
        assert!(status.success(), "it failed in its own process");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let state = &(*crate::testing::state(&app).await).clone();
    let bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    // A lost answer brings the same order again, and every other refusal ends it.
    let refusals = [orbit_proto::ORDER_UNAVAILABLE, code::ORDER_INVALID];
    let said = format!("cannot read {SECRET}");
    *n1.orders.refusals.lock().unwrap() = refusals
        .map(|code| Refusal::new(code, said.as_str()))
        .into();
    let id = new_order("n1").await;
    let error = within("the order", ping(state, "n1", &id)).await;
    let error = error.unwrap_err();
    assert_eq!(error.code(), code::ORDER_INVALID);
    assert!(!format!("{error} {error:?}").contains(SECRET));
    let came: Vec<_> = {
        let came = n1.orders.came.lock().unwrap();
        came.iter().map(|order| order.order_id.clone()).collect()
    };
    assert_eq!(came, [id.clone(), id.clone()]);
    assert!(n1.orders.ran().is_empty());
    within("the order", ping(state, "n1", &id)).await.unwrap();

    // The action itself fails, and says what it was given: as it was, as a program reads or prints it, or a part of it. It may even
    // make its code of it.
    let environment =
        json!({"DB_PASSWORD": format!("{SECRET} pa$$\\word"), "PIN": "4711", "WORD": "hunter"});
    let environment = crate::validation::instance::render_env(environment.as_object().unwrap());
    let params = json!({"password": SECRET, "environment": environment});
    let said = [
        SECRET,
        "c3ludGhldGljLWh1bnRlcjI=",
        "…tic-hunter2",
        "synthetic-\n    hunter2",
        "pa$$\\word",
        "pin 4711",
        "hunter",
    ];
    for (n, words) in said.into_iter().enumerate() {
        let known = n % 2 == 0;
        let code = if known {
            "deployment.step_failed"
        } else {
            "deployment.hunter"
        };
        let shown = if known {
            code
        } else {
            orbit_proto::ACTION_FAILED
        };
        let error = JobError::coded(code, format!("config: {words} is refused")).with_step(words);
        let mut fails = ActionResult::failure(Uuid::nil(), error);
        fails.output =
            json!({"evidence": 7, "runner_name": "run-7", "stderr": words, "note": words});
        *n1.orders.fails.lock().unwrap() = Some(fails);
        let hidden = |text: &str| said.iter().all(|words| !text.contains(words));

        let op = record("n1", kind::ACTION, json!({})).await.unwrap();
        let (operation, id) = (op.id, first_order_id(op.id, action::PING));
        let given = params.clone();
        run(state, op, move |s| async move {
            send_action(&s, "n1", action::PING, given).await
        });
        let ended = within("the job", wait_settled(state, operation, LIMIT)).await;
        let ended = ended.unwrap();
        assert_eq!(ended.error_code.as_deref(), Some(shown));
        assert!(
            ended
                .error
                .as_deref()
                .unwrap()
                .starts_with(&format!("{shown}: node n1 did not"))
        );
        assert!(hidden(&json!(ended).to_string()), "{ended:?}");
        // The journal says it again: to the job that sends the order again, to one that has other values by now or none, and to
        // whoever only asks.
        for params in [
            params.clone(),
            json!({"password": "synthetic-other"}),
            json!({}),
        ] {
            let again = send_order_receipt(state, "n1", action::PING, params, id.clone()).await;
            let recalled = recall_order_journal(state, "n1", action::PING, &id, LIMIT).await;
            let waited = wait_order_receipt(state, "n1", &id, LIMIT).await;
            for receipt in [again, recalled, waited] {
                let receipt = receipt.unwrap();
                assert!(hidden(&format!("{receipt:?}")), "{receipt:?}");
                assert!(!receipt.ok && receipt.failed_step.is_none());
                assert_eq!(receipt.output["evidence"], 7);
                assert_eq!(receipt.output["runner_name"], "run-7");
                assert_eq!(receipt.error_code.as_deref(), Some(shown));
            }
        }
    }
    // An order that holds nothing of the kind keeps its node's words.
    let error = JobError::coded("node.busy", "an update is in progress");
    *n1.orders.fails.lock().unwrap() = Some(ActionResult::failure(Uuid::nil(), error));
    let id = new_order("n1").await;
    let error = send_order(state, "n1", action::PING, json!({"name": "x"}), id.clone()).await;
    let recalled = recall_order_journal(state, "n1", action::PING, &id, LIMIT).await;
    for error in [
        error.unwrap_err(),
        recalled.unwrap().into_result().unwrap_err(),
    ] {
        assert_eq!(error.message(), "node.busy: an update is in progress");
    }

    // Nor does a receipt, whether it is stored, refused or cannot be written or read.
    bus_orders::answer_nodes(state);
    let id = new_removal("n1").await;
    let pinned = db::order_transports::pin(&id, "n1", Some(Transport::Bus)).await;
    pinned.unwrap();
    let begun = db::order_transports::begin(&id, "n1", REMOVE, Utc::now(), true).await;
    begun.unwrap();
    for (prepare, code) in [
        (
            "CREATE TRIGGER full BEFORE UPDATE ON order_transports BEGIN SELECT RAISE(ABORT, 'no'); END",
            Some(crate::asks::FAILED),
        ),
        ("DROP TRIGGER full", None),
        (
            "UPDATE order_transports SET receipt = '\"synthetic-hunter2\"' WHERE receipt IS NOT NULL",
            Some(ask::DENIED),
        ),
    ] {
        db::sql(prepare).unwrap().statement().await.unwrap();
        let offered = state
            .asks
            .test_ask(ask::RECEIPT, "n1", receipt(&id, removed()));
        let refused = offered.await.err().map(|refusal| refusal.code);
        assert_eq!(refused.as_deref(), code, "{prepare}");
    }
    let short = Duration::from_millis(300);
    let unread = wait_order_receipt(state, "n1", &id, short).await;
    assert!(!format!("{:?}", unread.unwrap_err()).contains(SECRET));

    let log = std::fs::read_to_string(&path).unwrap();
    assert!(log.contains("the order has no answer yet"), "{log}");
    assert!(
        log.contains("a node's request failed") && log.contains("whether an order has a receipt")
    );
    assert!(!log.contains(SECRET));
    assert!(log.contains("operation finished"));
    for words in said {
        assert!(!log.contains(words), "{words}");
    }
}

/// The nodes of an order are prepared before it goes out for the first time, and never again: it may run then, on either
/// transport.
#[test]
fn runtimes_are_prepared_only_before_the_first_send() {
    static PREPARED: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn prepare<'a>(
        _: &'a AppState,
        node: &'a str,
        _: Option<&'a orbit_proto::runtimes::Selection>,
    ) -> futures::future::BoxFuture<'a, JobResult> {
        PREPARED.lock().unwrap().push(node.to_owned());
        Box::pin(async { Ok(json!({})) })
    }
    let app = crate::testing::testing_with(|state| state.hooks.converge_runtimes = Some(prepare));
    laravel::testing::__run(app.scope(async || {
        let state = &*crate::testing::state(&app).await;
        for name in ["n1", "n2"] {
            db::insert_node(name, name, &[], Utc::now()).await.unwrap();
        }
        let prepared = || std::mem::take(&mut *PREPARED.lock().unwrap());
        for transport in [Transport::Nats, Transport::Bus] {
            let (first, other) = (new_order("n1").await, new_order("n1").await);
            db::order_transports::pin(&other, "n1", Some(transport))
                .await
                .unwrap();
            db::order_transports::pin(&first, "n2", Some(transport))
                .await
                .unwrap();
            ensure_runtimes(state, &["n1", "n2"], ("n1", &first))
                .await
                .unwrap();
            assert_eq!(prepared(), ["n1", "n2"], "neither is this order");
            db::order_transports::pin(&first, "n1", Some(transport))
                .await
                .unwrap();
            ensure_runtimes(state, &["n1", "n2"], ("n1", &first))
                .await
                .unwrap();
            assert!(prepared().is_empty());
        }
    }));
}

tokio::task_local! {
    /// What the task asks the database, and nothing that runs beside it.
    static ASKED: Arc<Mutex<Vec<String>>>;
}

fn listen() {
    laravel::db::listen(|query| {
        let _ = ASKED.try_with(|asked| asked.lock().unwrap().push(query.sql.to_string()));
    });
}

/// What `work` asks the database once somebody does [`listen`].
async fn asked_by<T>(work: impl Future<Output = T>) -> (T, Vec<String>) {
    let asked = Arc::new(Mutex::default());
    let done = ASKED.scope(Arc::clone(&asked), work).await;
    let statements = std::mem::take(&mut *asked.lock().unwrap());
    (done, statements)
}

/// Each of `statements` is the one that `starts` says, in this order.
fn assert_statements(statements: &[String], starts: &[&str]) {
    assert_eq!(statements.len(), starts.len(), "{statements:#?}");
    for (statement, start) in statements.iter().zip(starts) {
        assert!(statement.starts_with(start), "{statement} is not {start}");
    }
}

/// The Hub has one connection to its database, which every order waits for.
#[laravel::test(app = app)]
async fn a_new_order_on_the_bus_takes_five_statements_in_two_writes(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    let bus = live_bus(state).await;
    node(state, "n1", "10.44.0.22").await;
    let n1 = join(&bus, state, "n1").await;
    listen();
    let id = new_order("n1").await;
    let (sent, statements) = within("the order", asked_by(ping(state, "n1", &id))).await;
    assert_eq!(sent.unwrap(), json!({"over": "bus"}));
    // Beside the five there is only the beginning of the one transaction. That the order ended is a write of its own.
    assert_statements(
        &statements,
        &[
            "SELECT id, seal_key FROM nodes",
            "SELECT n.name, n.wireguard_ip FROM node_roles",
            "BEGIN",
            "WITH target AS",
            "SELECT private_key FROM hub_signing_key",
            "UPDATE order_transports SET unfinished_until = NULL",
        ],
    );
    assert_eq!(n1.orders.ran(), [id]);
    assert_eq!(unfinished("n1").await, 0);
}

/// A node that only the records have on the bus: whatever is sent there waits.
async fn on_silent_bus(state: &AppState) {
    node(state, "a", "10.44.0.21").await;
    db::set_role("a", orbit_proto::BUS_ROLE, "active", Utc::now())
        .await
        .unwrap();
    node(state, "n1", "10.44.0.22").await;
    presence::test_bus(state, "n1", Some(1)).await;
}

async fn records() -> String {
    let rows = db::sql(
        "SELECT json_group_array(json_array(rowid, order_id, node, transport, kind, unfinished_until, secrets, receipt))
         FROM order_transports",
    );
    rows.unwrap().scalar::<String>().await.unwrap().unwrap()
}

/// Whether somebody is told to look for an order that nobody waits for any more.
fn abandoned(state: &AppState) -> bool {
    use futures::FutureExt as _;
    state.bus_link.abandoned().now_or_never().is_some()
}

#[laravel::test(app = app)]
async fn an_order_that_cannot_be_signed_leaves_the_records_as_they_were(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    on_silent_bus(state).await;
    db::hub_key::signing_key().await.unwrap();
    let to = db::node_ids::require("n1").await.unwrap();
    let (new, sent, ended) = (
        new_order("n1").await,
        new_order("n1").await,
        new_order("n1").await,
    );
    let until = Utc::now() + Duration::from_secs(5);
    for id in [&sent, &ended] {
        let bus = Some(Transport::Bus);
        let begun = db::order_transports::pin_and_begin(id, to, "n1", bus, "before", until, false);
        begun.await.unwrap();
    }
    db::order_transports::ended(&ended, "n1", None)
        .await
        .unwrap();
    let before = records().await;
    let rename = async |statement: &'static str| {
        db::sql(statement).unwrap().statement().await.unwrap();
    };
    let small = json!({"password": SECRET});
    let large = json!({"password": SECRET.repeat(orbit_bus_proto::MAX_PAYLOAD / SECRET.len())});
    let long = Duration::from_secs(u64::try_from(order::LONGEST).unwrap());
    for id in [&new, &sent, &ended] {
        let refused = async |params: &Value, timeout| {
            let bus = Some(Transport::Bus);
            let begun = begin_order(state, (to, "n1"), id, bus, action::PING, params, timeout);
            let error = begun.await.err().expect("it cannot be sent");
            assert!(!format!("{error} {error:?}").contains(SECRET));
            assert_eq!(records().await, before, "{error}");
            assert!(!state.bus_link.waits(id, "n1"));
            assert!(!abandoned(state), "nobody gave an order up");
            error
        };
        let error = refused(&small, long).await;
        assert_eq!(error.code(), "operation.too_long");
        let error = refused(&large, ACTION_TIMEOUT).await;
        assert_eq!(error.code(), "order.too_large");
        rename("ALTER TABLE hub_signing_key RENAME TO away").await;
        let error = refused(&small, ACTION_TIMEOUT).await;
        assert!(error.message().contains("database error"), "{error}");
        // So it is for whoever sends one.
        let error = ping(state, "n1", id).await.unwrap_err();
        assert!(error.message().contains("database error"), "{error}");
        assert_eq!(records().await, before);
        rename("ALTER TABLE away RENAME TO hub_signing_key").await;
    }
    assert_eq!(unfinished("n1").await, 1, "the one from before");
    let bus = Some(Transport::Bus);
    let begun = begin_order(state, (to, "n1"), &new, bus, "ping", &small, ACTION_TIMEOUT).await;
    assert!(matches!(begun, Ok(Begun::Bus(_))));
    assert_eq!(unfinished("n1").await, 2);
    assert!(state.bus_link.waits(&new, "n1"));
    drop(begun);
    assert!(abandoned(state), "it may have gone out");
}

#[laravel::test(app = app)]
async fn an_order_on_nats_has_nobody_look_for_orders_on_the_bus(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    node(state, "n1", "10.44.0.22").await;
    for _ in 0..2 {
        let id = new_order("n1").await;
        let sent = within("the order", ping(state, "n1", &id)).await;
        assert_eq!(sent.unwrap(), json!({"over": "nats"}));
        assert!(!state.bus_link.waits(&id, "n1"));
        assert!(!abandoned(state));
    }
}

/// The job was cancelled before it sends its order again, which has its receipt. Nobody is asked about it, as nobody may be there.
#[laravel::test(app = app)]
async fn a_cancelled_job_takes_the_receipt_of_its_order_and_asks_nobody(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    on_silent_bus(state).await;
    listen();
    let id_of_n1 = identity("n1").await;
    let worked = ActionResult::success(Uuid::nil(), json!({"state": {"node": id_of_n1}}));
    let cancelled = JobError::coded(rpc::CANCELLED, format!("stopped at {SECRET}"));
    let cancelled = ActionResult::failure(Uuid::nil(), cancelled);
    for (result, status) in [(worked, Status::Succeeded), (cancelled, Status::Cancelled)] {
        let op = record("n1", kind::ACTION, json!({})).await.unwrap();
        let (operation, id) = (op.id, first_order_id(op.id, REMOVE));
        let to = db::node_ids::require("n1").await.unwrap();
        let (bus, until) = (Some(Transport::Bus), Utc::now() + Duration::from_secs(300));
        let begun = db::order_transports::pin_and_begin(&id, to, "n1", bus, REMOVE, until, true);
        begun.await.unwrap();
        let stored = async {
            db::sql("UPDATE operations SET status = 'running' WHERE id = ?1")
                .unwrap()
                .bind(operation.to_string())
                .statement()
                .await
                .unwrap();
            db::order_transports::store_receipt(&id, "n1", REMOVE, &result).await
        };
        assert!(stored.await.unwrap());
        db::sql("UPDATE operations SET status = 'queued' WHERE id = ?1")
            .unwrap()
            .bind(operation.to_string())
            .statement()
            .await
            .unwrap();

        let (go, gate) = tokio::sync::oneshot::channel::<()>();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let notes = Arc::clone(&asked);
        let given = id.clone();
        run(state, op, move |s| async move {
            gate.await.unwrap();
            let params = json!({"password": SECRET});
            let sends = send_order(&s, "n1", REMOVE, params, given);
            let (sent, statements) = asked_by(sends).await;
            *notes.lock().unwrap() = statements;
            sent
        });
        within("the request", async {
            while !state.operation_runs.request(operation) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        go.send(()).unwrap();
        let soon = Duration::from_secs(5);
        let ended = tokio::time::timeout(soon, wait_settled(state, operation, LIMIT)).await;
        let ended = ended.expect("nobody is asked").unwrap();
        assert_eq!(ended.status, status, "{ended:?}");
        assert!(!json!(ended).to_string().contains(SECRET), "{ended:?}");
        if status == Status::Succeeded {
            assert_eq!(ended.result.unwrap(), json!({"state": {"node": "n1"}}));
        } else {
            assert_eq!(ended.error_code.as_deref(), Some(rpc::CANCELLED));
        }
        assert_statements(
            &asked.lock().unwrap(),
            &[
                "SELECT id, seal_key FROM nodes",
                "SELECT n.name, n.wireguard_ip FROM node_roles",
                "BEGIN",
                "WITH target AS",
            ],
        );
        assert!(!state.bus_link.waits(&id, "n1"));
        assert!(!abandoned(state));
    }
    assert!(over_nats(state).is_empty());
}

/// What was decided before counts before anything is proposed, where the proposal could refuse the order.
#[laravel::test(app = app)]
async fn an_order_that_its_node_could_refuse_is_looked_up_first(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    on_silent_bus(state).await;
    // It is on nothing but the bus that it runs itself.
    db::insert_node("own", "own", &[], Utc::now())
        .await
        .unwrap();
    db::access::set_address("own", Some("10.44.0.23"))
        .await
        .unwrap();
    db::set_nats_key("own", "own").await.unwrap();
    db::delete_role("a", orbit_proto::BUS_ROLE).await.unwrap();
    db::set_role("own", orbit_proto::BUS_ROLE, "active", Utc::now())
        .await
        .unwrap();
    presence::test_bus(state, "own", Some(2)).await;
    let op = record("own", kind::ACTION, json!({})).await.unwrap();
    let id = first_order_id(op.id, action::ROLE_REMOVE);
    let begins = async |node: &str, kind: &str, params: Value, id: &str| {
        let mut sends = Box::pin(send_order(state, node, kind, params, id.to_owned()));
        let begun = async {
            while unfinished(node).await == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::select! {
            ended = &mut sends => Err(ended.unwrap_err()),
            () = within("the order", begun) => Ok(()),
        }
    };
    let stop = || json!({"role": "bus", "purge": false});
    let refused = begins("own", action::ROLE_REMOVE, stop(), &id).await;
    assert_eq!(refused.unwrap_err().code(), "bus.node_not_on_nats");
    assert_eq!(saved(&id).await, None);
    let bus = db::order_transports::pin(&id, "own", Some(Transport::Bus)).await;
    assert_eq!(bus.unwrap(), Transport::Bus);
    begins("own", action::ROLE_REMOVE, stop(), &id)
        .await
        .unwrap();

    // A node without a seal key gets what goes over the bus, and nothing else.
    db::insert_node("open", "open", &[], Utc::now())
        .await
        .unwrap();
    db::set_nats_key("open", "open").await.unwrap();
    let (first, second) = (new_order("open").await, new_order("open").await);
    let ping = || json!({"password": SECRET});
    presence::test_bus(state, "open", Some(3)).await;
    begins("open", action::PING, ping(), &first).await.unwrap();
    presence::test_bus(state, "open", None).await;
    presence::test_connect(state, "open", ConnId::new("test", 1), Utc::now()).await;
    db::order_transports::ended(&first, "open", None)
        .await
        .unwrap();
    let refused = begins("open", action::PING, ping(), &second).await;
    let refused = refused.unwrap_err();
    assert!(
        refused.message().contains("has no seal key yet"),
        "{refused}"
    );
    assert_eq!(saved(&second).await, None, "nothing is decided");
    begins("open", action::PING, ping(), &first).await.unwrap();
    assert_eq!(saved(&first).await.as_deref(), Some("bus"));
    assert!(over_nats(state).is_empty());
}

/// A request found its node by name, and the name is another node's by the time it sends the order.
#[laravel::test(app = app)]
async fn an_order_never_goes_to_the_next_node_of_a_name(app: Application) {
    let state = &(*crate::testing::state(&app).await).clone();
    on_silent_bus(state).await;
    let n1 = db::node_ids::require("n1").await.unwrap();
    let id = new_order("n1").await;
    let request = crate::node_rename::request(state, async {
        let target = db::node_dispatch_target("n1").await.unwrap().unwrap();
        assert_eq!(target.0, n1);
        assert_eq!(target.1, db::node_seal_key("n1").await.unwrap().unwrap());
        let renaming = crate::node_rename::Renaming::begin(state).await;
        db::transaction(async move |_| renaming.rename(n1, "n3").await)
            .await
            .unwrap();
        db::insert_node("n1", "n1", &[], Utc::now()).await.unwrap();
        db::set_nats_key("n1", "next").await.unwrap();
        presence::test_bus(state, "n1", Some(4)).await;
        assert_eq!(db::node_dispatch_target("n1").await.unwrap(), None);
        let error = ping(state, "n1", &id).await.unwrap_err();
        assert!(error.message().contains("node n1 not found"), "{error}");
        assert_eq!(saved(&id).await, None);
    });
    request.await;
    let next = db::node_dispatch_target("n1").await.unwrap().unwrap();
    assert_ne!(next.0, n1, "a later request means the next one");
}
