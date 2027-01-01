//! A node that removes itself over the message bus, with both real ends: the Hub's orders, records and revocations, and the agent's
//! orders, journal and receipts. Only what the action itself does to a machine is left out.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::{DateTime, Utc};
use laravel::Application;
use orbit_agent::bus_orders::{BusOrders, BusReceipts, Serving};
use orbit_agent::journal::Journal;
use orbit_agent::lane::HubKey;
use orbit_agent::orders::{ClaimBusy, OrderDelivery, OrderHandler, should_stop_self};
use orbit_bus_client::Client;
use orbit_bus_proto::{Refusal, code};
use orbit_hub_core::asks::{self, Asks};
use orbit_hub_core::bus_orders;
use orbit_proto::{ActionRequest, ActionResult, Order, action, ask};
use serde_json::json;

use crate::access::{AccessRemovalHook as _, Revocation};
use crate::api::tests::{call, finished, state};
use crate::live_bus::{LiveBus, eventually, identity};
use crate::{AppState, db, operations};

const NODE: &str = "leaver";
const SECRET: &str = "synthetic-hunter2";

/// The platform's part of an agent: an action that only says that it worked, and what came of it.
#[derive(Clone, Default)]
struct Platform {
    running: Arc<Mutex<HashSet<String>>>,
    ran: Arc<AtomicUsize>,
    /// How often the order was given up as its receipt was not confirmed.
    unconfirmed: Arc<AtomicUsize>,
    /// How often the agent ended.
    ended: Arc<AtomicUsize>,
}

struct Claim(Platform, String);

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.running.lock().unwrap().remove(&self.1);
    }
}

impl OrderHandler for Platform {
    type Claim = Claim;
    type After = ();

    fn claim(&self, id: &str) -> Result<Claim, ClaimBusy> {
        if !self.running.lock().unwrap().insert(id.to_owned()) {
            return Err(ClaimBusy::Running);
        }
        Ok(Claim(self.clone(), id.to_owned()))
    }

    async fn execute<D: OrderDelivery>(
        &self,
        _: &D,
        _: &Claim,
        _: bool,
        _: DateTime<Utc>,
        request: ActionRequest,
        _: Duration,
    ) -> (ActionResult, Option<()>) {
        self.ran.fetch_add(1, Ordering::SeqCst);
        let output = json!({"unit": "orbit-agent.service", "systemd": true, "stopping": true});
        (ActionResult::success(request.id, output), None)
    }

    async fn on_receipt_failed(&self, _: Option<()>) {
        self.unconfirmed.fetch_add(1, Ordering::SeqCst);
    }

    async fn on_settled(
        &self,
        order: &Order,
        result: &ActionResult,
        _: bool,
        _: bool,
        _: Option<()>,
    ) {
        if should_stop_self(&order.kind, result) {
            self.ended.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// A node on the fleet's bus with the agent's own orders.
struct Agent {
    platform: Platform,
    journal: Journal,
    bus: LiveBus,
    _client: Client,
    _serving: Serving,
    _dir: tempfile::TempDir,
}

impl Agent {
    async fn start(state: &AppState) -> Self {
        bus_orders::answer_nodes(state);
        let bus = LiveBus::serving(state).await;
        db::insert_node(NODE, NODE, &[], Utc::now()).await.unwrap();
        db::access::set_address(NODE, Some("10.44.0.31"))
            .await
            .unwrap();
        db::sql("UPDATE nodes SET platform = 'linux', agent = 1 WHERE name = ?1")
            .unwrap()
            .bind(NODE)
            .statement()
            .await
            .unwrap();
        let client = bus.join(state, NODE).await;
        let (platform, dir) = (Platform::default(), tempfile::tempdir().unwrap());
        let journal = Journal::open(dir.path()).unwrap();
        let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
        let id = identity(NODE).await;
        let orders = BusOrders::new(
            &id,
            HubKey::new(Some(hub.to_bytes())),
            journal.clone(),
            platform.clone(),
            BusReceipts::new(client.clone(), &id),
        );
        let serving = orders.serve(&client).await.unwrap();
        Self {
            platform,
            journal,
            bus,
            _client: client,
            _serving: serving,
            _dir: dir,
        }
    }

    fn ended(&self) -> usize {
        self.platform.ended.load(Ordering::SeqCst)
    }

    /// The agent ends, and a while later it has done so once, after one run of the order.
    async fn ends_once(&self) {
        eventually(async || self.ended() > 0).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(self.ended(), 1);
        assert_eq!(self.platform.ran.load(Ordering::SeqCst), 1);
    }
}

/// The first `node.remove` of a new Operation of `kind`, as its job sends it. Only the removal of a whole node claims that.
async fn removal(kind: &str) -> String {
    if kind == operations::kind::NODE_REMOVE {
        let refused = db::node_removal::claim(NODE, false, Utc::now()).await;
        assert_eq!(refused.unwrap(), None);
    }
    let op = operations::record(NODE, kind, json!({})).await;
    operations::first_order_id(op.unwrap().id, action::NODE_REMOVE)
}

async fn remove(state: &AppState, id: &str) -> operations::JobResult {
    let (kind, params) = (action::NODE_REMOVE, json!({"password": SECRET}));
    operations::send_order(state, NODE, kind, params, id.to_owned()).await
}

async fn stored(id: &str) -> Option<ActionResult> {
    db::order_transports::receipt(id, NODE).await.unwrap()
}

/// The Hub's own answer to a receipt, for a test that stands between it and the node.
fn answers(state: &AppState) -> Asks {
    let hub = AppState {
        asks: Asks::default(),
        ..state.clone()
    };
    bus_orders::answer_nodes(&hub);
    hub.asks
}

/// The whole `node:remove`. The Hub deletes the node and takes its access to the bus away as soon as the order ended, and the agent
/// has heard by then that it can end.
#[laravel::test(app = crate::app::testing)]
async fn a_node_is_removed_over_the_bus_and_its_agent_ends_once(app: Application) {
    let s = state(&app).await;
    let agent = Agent::start(&s).await;
    let path = format!("/api/v1/nodes/{NODE}");
    let (status, accepted) = call(&s, Method::DELETE, &path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let id = accepted["data"]["id"].as_str().unwrap();
    let done = finished(&s, id).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["result"]["contacted"], true, "{done}");
    assert_eq!(done["result"]["agent"]["stopping"], true, "{done}");
    assert!(db::get_node(NODE).await.unwrap().is_none());
    agent.ends_once().await;
    assert_eq!(agent.platform.unconfirmed.load(Ordering::SeqCst), 0);
}

/// The Hub stored the receipt, and its answer got lost on the way. The removal is over for the Hub, which sends nothing more. The
/// agent offers the receipt again, hears that the Hub has it, and ends.
#[laravel::test(app = crate::app::testing)]
async fn an_agent_whose_confirmation_was_lost_ends_without_another_order(app: Application) {
    let state: AppState = (*state(&app).await).clone();
    let agent = Agent::start(&state).await;
    let (hub, offered) = (answers(&state), Arc::new(AtomicUsize::new(0)));
    let count = Arc::clone(&offered);
    state.asks.on_bytes(ask::RECEIPT, move |node, payload| {
        let (hub, first) = (hub.clone(), count.fetch_add(1, Ordering::SeqCst) == 0);
        async move {
            let answer = hub.test_ask(ask::RECEIPT, &node, payload).await?;
            if first {
                // As the bus answers for a Hub that it lost meanwhile.
                return Err(Refusal::new(code::SERVICE_LOST, SECRET));
            }
            Ok(answer)
        }
    });

    let id = removal(operations::kind::NODE_REMOVE).await;
    assert_eq!(remove(&state, &id).await.unwrap()["stopping"], true);
    assert_eq!(offered.load(Ordering::SeqCst), 1);
    assert_eq!(agent.ended(), 0, "it does not know yet");
    let receipt = stored(&id).await;
    assert!(receipt.is_some());

    agent.ends_once().await;
    assert_eq!(offered.load(Ordering::SeqCst), 2);
    assert_eq!(stored(&id).await, receipt);
}

/// The Hub and everybody else lose the bus after the node did what `path` asks for and before the Hub has the receipt, for longer
/// than the order may take. So the removal fails and the node stays one of the fleet. The receipt that the node offers once the bus
/// is back is too late: the agent and its journal stay, and the next removal works.
async fn an_outage_outlasts_the_removal(app: &Application, path: &str) {
    let s = state(app).await;
    let state: AppState = (*s).clone();
    let mut agent = Agent::start(&state).await;
    if state.is_serving_node(NODE) {
        // Whoever may use the Hub may remove its host's agent.
        let caller = orbit_hub_core::testing::SERVING_NODE;
        db::access::add_grant(caller, NODE, Utc::now())
            .await
            .unwrap();
    }
    state.asks.on(ask::RECEIPT, async |_, _| {
        Err::<(), _>(Refusal::new(asks::NOT_READY, SECRET))
    });
    let (status, accepted) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let operation: uuid::Uuid = accepted["data"]["id"].as_str().unwrap().parse().unwrap();
    let id = operations::first_order_id(operation, action::NODE_REMOVE);
    eventually(async || agent.platform.unconfirmed.load(Ordering::SeqCst) > 0).await;
    agent.bus.stop().await;
    let now = async || db::get_operation(operation).await.unwrap().unwrap();
    assert!(now().await.status.is_open());

    // Nobody but the removal and the agent's offers waits for anything meanwhile.
    tokio::time::pause();
    while now().await.status.is_open() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::resume();
    let failed = now().await;
    assert_eq!(failed.status, db::Status::Failed, "{failed:?}");
    assert_eq!(failed.error_code.as_deref(), Some("operation.timed_out"));
    assert!(!db::node_removal::claimed(NODE).await.unwrap());

    // What the Hub itself says to the node from now on.
    let (hub, said) = (answers(&state), Arc::new(Mutex::new(Vec::new())));
    let hears = Arc::clone(&said);
    state.asks.on_bytes(ask::RECEIPT, move |node, payload| {
        let (hub, hears) = (hub.clone(), Arc::clone(&hears));
        async move {
            let answer = hub.test_ask(ask::RECEIPT, &node, payload).await;
            let code = answer.as_ref().err().map(|refusal| refusal.code.clone());
            hears.lock().unwrap().push(code);
            answer
        }
    });
    agent.bus.start().await;
    eventually(async || !said.lock().unwrap().is_empty()).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    for code in said.lock().unwrap().iter() {
        assert_eq!(code.as_deref(), Some(ask::DENIED));
    }
    assert_eq!(agent.ended(), 0, "the Hub still counts on the node");
    assert_eq!(stored(&id).await, None);
    let kept = agent.journal.get(&id).unwrap().unwrap().result.unwrap();
    assert!(kept.ok);
    let node = db::get_node(NODE).await.unwrap().unwrap();
    assert!(node.agent && node.nats_key.is_some());

    let on_bus = Some(crate::presence::Transport::Bus);
    eventually(async || state.presence.transport(NODE) == on_bus).await;
    let (status, accepted) = call(&s, Method::DELETE, path, Some(json!({"force": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{accepted}");
    let done = finished(&s, accepted["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    eventually(async || agent.ended() > 0).await;
    assert_eq!(agent.platform.ran.load(Ordering::SeqCst), 2, "one for each");
}

#[laravel::test(app = crate::app::testing)]
async fn a_receipt_that_outlives_its_failed_removal_ends_no_agent(app: Application) {
    an_outage_outlasts_the_removal(&app, &format!("/api/v1/nodes/{NODE}")).await;
}

fn serving_leaver() -> Application {
    crate::app::testing_with(|state| state.serving_node = Some(NODE.into()))
}

#[laravel::test(app = serving_leaver)]
async fn a_receipt_that_outlives_its_failed_agent_removal_ends_no_agent(app: Application) {
    an_outage_outlasts_the_removal(&app, &format!("/api/v1/nodes/{NODE}/agent")).await;
}

/// The node's identity changes while the Hub has no receipt yet, so for a moment the node is a stranger to the bus. That is no word of
/// the Hub that it has the receipt: the agent keeps its journal and stays. The change is given up, and the agent ends once the
/// Hub stored the receipt.
async fn kept_off_the_bus_for_a_moment(app: &Application, kind: &str) {
    let state: AppState = (*state(app).await).clone();
    let agent = Agent::start(&state).await;
    state.asks.on(ask::RECEIPT, async |_, _| {
        Err::<(), _>(Refusal::new(asks::NOT_READY, SECRET))
    });
    let id = removal(kind).await;
    let given_up = async {
        eventually(async || agent.platform.unconfirmed.load(Ordering::SeqCst) > 0).await;
    };
    tokio::select! {
        ended = remove(&state, &id) => panic!("{ended:?}"),
        () = given_up => {}
    }

    let claim = state.locks.claim_revoking([NODE]).await.unwrap();
    let hook = orbit_hub_core::bus_link::AccessRemoval;
    hook.revoke(&state, NODE, Revocation::Identity)
        .await
        .unwrap();
    let off = async || state.presence.transport(NODE).is_none();
    eventually(off).await;
    // The Hub would take the receipt, and nobody lets the node in to offer it.
    bus_orders::answer_nodes(&state);
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(off().await);
    assert_eq!(agent.ended(), 0);
    assert_eq!(stored(&id).await, None);
    let kept = agent.journal.get(&id).unwrap().unwrap().result.unwrap();
    assert!(kept.ok);

    drop(claim);
    if db::node_removal::claimed(NODE).await.unwrap() {
        // The Hub does not let in who is to leave, unless whoever changed it says that this is over.
        orbit_hub_core::bus_link::reidentified(&state, NODE).await;
    }
    agent.ends_once().await;
    assert_eq!(stored(&id).await, Some(kept));
    drop(agent.bus);
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_that_is_kept_off_the_bus_for_a_moment_keeps_its_result(app: Application) {
    kept_off_the_bus_for_a_moment(&app, operations::kind::NODE_REMOVE).await;
}

#[laravel::test(app = crate::app::testing)]
async fn an_agent_that_is_kept_off_the_bus_for_a_moment_keeps_its_result(app: Application) {
    kept_off_the_bus_for_a_moment(&app, operations::kind::NODE_AGENT_REMOVE).await;
}
