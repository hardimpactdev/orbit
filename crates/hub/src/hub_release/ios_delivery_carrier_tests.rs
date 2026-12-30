//! What carries the unsigned archive of an iOS delivery to the delivery Mac.

use std::collections::VecDeque;
use std::sync::OnceLock;

use orbit_bus_proto::{fleet, order::Order};
use orbit_hub_core::presence;
use orbit_proto::rpc::{self, Call as _};
use orbit_proto::{ActionError, ActionResult};

use super::*;
use crate::live_bus::LiveBus;

/// The build of an agent from before [`IOS_DELIVERY_BULK_INPUT_CAPABILITY`], to which the Mac is pinned.
const AGENT_PINNED: &str = "1111111111111111111111111111111111111111";

/// What the Mac answers to an order to prepare. The Hub may have changed what it knows of the Mac before.
type Turn = Box<dyn FnOnce(&AppState) -> Result<(), ActionError> + Send>;

/// The delivery Mac's agent. It reads each archive where its order says it is, and checks its bytes.
struct Mac {
    state: OnceLock<AppState>,
    /// Who the Mac is, which names its shelf in the Hub's artifact store.
    id: OnceLock<String>,
    /// What the next orders to prepare come to. They succeed once none is left.
    turns: Mutex<VecDeque<Turn>>,
    /// The input of each order to prepare, as it came.
    inputs: Mutex<Vec<Value>>,
}

impl Mac {
    fn answer(&self, params: &Value) -> Result<Value, ActionError> {
        let order: IosDeliveryOrder = serde_json::from_value(params.clone()).expect("an order");
        order.validate().expect("a valid order");
        let IosDeliveryOrder::Prepare { input, .. } = &order else {
            return Ok(ok_deliver_receipt(
                &order,
                "101",
                IosDeliveryStatus::Installed,
                false,
            ));
        };
        self.inputs.lock().unwrap().push(params["input"].clone());
        let state = self.state.get().expect("the Hub");
        let (id, key) = (self.id.get().expect("the Mac"), input.object_key.as_str());
        let kept = state.artifacts.open(Place::In(id), key);
        let archive = match input.carrier {
            Carrier::Bulk => {
                let (mut file, _) = kept.expect("the archive in the Hub's store");
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut file, &mut bytes).unwrap();
                bytes
            }
            Carrier::Nats => {
                assert!(kept.is_err(), "nothing waits on the other carrier");
                let agent = state.bus.agent().expect("the fake agent");
                agent.sent(key).expect("the archive in the bucket")
            }
        };
        assert_eq!(archive, make_inner_ios_zip());
        assert_eq!(archive.len() as u64, input.bytes);
        assert_eq!(sha256_of(&archive), input.sha256);
        let turn = self.turns.lock().unwrap().pop_front();
        turn.map_or(Ok(()), |turn| turn(state))?;
        Ok(ok_prepare_receipt(&order, "101"))
    }

    fn next(&self, turn: impl FnOnce(&AppState) -> Result<(), ActionError> + Send + 'static) {
        self.turns.lock().unwrap().push_back(Box::new(turn));
    }

    fn inputs(&self) -> Vec<Value> {
        self.inputs.lock().unwrap().clone()
    }

    fn carriers(&self) -> Vec<Value> {
        let inputs = self.inputs();
        inputs
            .iter()
            .map(|input| input["carrier"].clone())
            .collect()
    }
}

struct Rig {
    state: AppState,
    agent: Arc<Agent>,
    mac: Arc<Mac>,
    downloads: Arc<AtomicUsize>,
}

impl Rig {
    /// A fleet with the delivery Mac on NATS, which runs and is pinned to the agent `build`.
    async fn start(app: &Application, build: &str) -> Self {
        record_serving().await;
        change(Change::Enable).await.unwrap();
        let mac = Arc::new(Mac {
            state: OnceLock::new(),
            id: OnceLock::new(),
            turns: Mutex::default(),
            inputs: Mutex::default(),
        });
        let agent = Agent::new({
            let mac = Arc::clone(&mac);
            move |kind, params| match kind {
                action::MACOS_IOS_DELIVERY => mac.answer(params),
                rpc::CancelOrder::KIND => Ok(json!(rpc::CancelOrderReply::Fenced)),
                other => panic!("unexpected {other}"),
            }
        });
        let state = with_fake_agent(app, Arc::clone(&agent)).await;
        setup_delivery_mac(
            &state,
            &agent,
            DELIVERY_MAC,
            "10.44.0.21",
            &[],
            true,
            Some(build),
            Some(build),
            Some(build),
            default_targets("acme-ios", "primary-phone"),
        )
        .await;
        let id = db::node_ids::require(DELIVERY_MAC).await.unwrap();
        mac.id.set(id.to_string()).unwrap();
        let _ = mac.state.set(state.clone());
        Self {
            state,
            agent,
            mac,
            downloads: Arc::default(),
        }
    }

    /// The Mac reports the lane, the Hub's key as its pin, and with `reads` that it reads the carrier of an iOS input.
    async fn ready(&self, reads: bool) {
        bulk::test_ready(&self.state, &[DELIVERY_MAC]).await;
        reads_carrier(&self.state, reads);
    }

    async fn admit(&self, commit: &str, build: &str) -> (Operation, IosOperationInput) {
        let pipeline = make_ios_pipeline(
            "acme-ios",
            "acme-ios",
            "primary-phone",
            NodeSelector::default(),
            0,
            0,
            0,
        );
        let mut input = IosOperationInput::from_candidate(
            &pipeline,
            pipeline.ios_delivery.as_ref().unwrap(),
            &verified_candidate("acme-ios", commit, 900, 1),
            Some(build.into()),
        )
        .unwrap();
        input.target_node = Some(DELIVERY_MAC.into());
        let kind = kinds::MACOS_IOS_DELIVERY;
        let op = operations::record(DELIVERY_MAC, kind, json!(input)).await;
        (op.unwrap(), input)
    }

    async fn run(&self, (op, input): (Operation, IosOperationInput)) -> Operation {
        let (id, downloads) = (op.id, Arc::clone(&self.downloads));
        let candidate = verified_candidate("acme-ios", &input.source_commit, 900, 1);
        let found = ProductDiscovery::Candidate(candidate.clone());
        let inspection = inspection_for(&[&input.source_commit], vec![("acme-ios", found)]);
        operations::run_and_wait(&self.state, op, move |state| {
            run_ios_delivery_operation(
                state,
                id,
                input,
                fast_backoff(),
                || async { Ok(true) },
                move |_, _, _, _| {
                    let eligible = eligible_revalidation(&inspection, &candidate);
                    async move { Ok(eligible) }
                },
                move |_| {
                    downloads.fetch_add(1, Ordering::SeqCst);
                    async { Ok(write_downloaded_outer_zip(&default_outer_ios_zip())) }
                },
            )
        })
        .await
        .expect("the job")
    }

    async fn deliver(&self, commit: &str) -> Operation {
        self.run(self.admit(commit, AGENT_FRESH).await).await
    }

    /// Nothing that was staged for the Mac is left, on either carrier.
    fn assert_clean(&self) {
        assert_eq!(self.agent.stored_object_count(), 0);
        let id = self.mac.id.get().unwrap();
        for input in self.mac.inputs() {
            let key = input["object_key"].as_str().unwrap();
            assert!(self.state.artifacts.open(Place::In(id), key).is_err());
        }
    }
}

fn reads_carrier(state: &AppState, reads: bool) {
    let mut known = state.node_states.known_roles(DELIVERY_MAC);
    let capability = IOS_DELIVERY_BULK_INPUT_CAPABILITY;
    known.capabilities.retain(|c| c != capability);
    if reads {
        known.capabilities.push(capability.into());
    }
    state.node_states.record_known_roles(DELIVERY_MAC, known);
}

fn unavailable(_: &AppState) -> Result<(), ActionError> {
    let interrupted = "failed to download CI unsigned iOS archive: bulk.connection_failed: ended";
    Err(ActionError::coded(error_code::UNAVAILABLE, interrupted))
}

fn assert_refused(op: &Operation, code: &str) {
    assert_eq!(op.status, Status::Failed);
    assert_eq!(op.error_code.as_deref(), Some(code), "{:?}", op.error);
}

/// The Mac's agent takes orders on the message bus, and NATS does not reach it.
#[laravel::test(app = crate::app::testing)]
async fn a_mac_on_the_bus_alone_gets_its_archive_over_the_lane_or_nothing(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    rig.ready(true).await;
    let address = Some("10.44.0.21");
    db::access::set_address(DELIVERY_MAC, address)
        .await
        .unwrap();
    presence::test_go_offline(&rig.state, DELIVERY_MAC, Utc::now()).await;
    let bus = LiveBus::serving(&rig.state).await;
    let client = bus.join(&rig.state, DELIVERY_MAC).await;
    assert!(!rig.state.presence.on_nats(DELIVERY_MAC));
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let (mac, id) = (Arc::clone(&rig.mac), rig.mac.id.get().unwrap().clone());
    let subject = fleet::to_node(&id, fleet::ORDER);
    let serving = client.serve_calls(&subject, move |request| {
        let now = Utc::now().timestamp();
        let answer = Order::verify(&request.payload, hub.as_bytes(), &id, now).map(|order| {
            let params = serde_json::from_slice(&order.params).unwrap();
            match mac.answer(&params) {
                Ok(output) => ActionResult::success(Uuid::nil(), output),
                Err(error) => ActionResult::failure(Uuid::nil(), error),
            }
        });
        async move { Ok(serde_json::to_vec(&answer?).unwrap().into()) }
    });
    let _serving = serving.await.unwrap();

    let done = rig.deliver(COMMIT_A).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
    assert_eq!(rig.mac.carriers(), [json!("bulk")]);
    rig.assert_clean();

    // The same Mac before its agent could read the carrier: neither way is there, so nothing is even downloaded for it.
    reads_carrier(&rig.state, false);
    let refused = rig.deliver(COMMIT_B).await;
    assert_refused(&refused, ERROR_CARRIER_UNAVAILABLE);
    assert_eq!(rig.downloads.load(Ordering::SeqCst), 1);
    assert_eq!(rig.mac.inputs().len(), 1);

    assert_eq!(rig.agent.object_moves(), [""; 0], "no bucket was used");
    assert!(rig.agent.runs().is_empty(), "all orders went over the bus");
}

/// The Mac gets the lane only when it has it, pinned this Hub's key and says that it reads the carrier. The order to any other
/// Mac says nothing of a carrier: an older agent refuses what it does not know.
#[laravel::test(app = crate::app::testing)]
async fn only_a_mac_that_reads_the_carrier_is_told_one(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    let own = db::hub_key::public_key().await.unwrap();
    let other = "A".repeat(43);
    let commit = |n: usize| format!("{n:040x}");
    for (n, (lane, pinned, reads, expected)) in [
        (true, Some(&own), true, json!("bulk")),
        // It pinned the key, but cannot read the carrier yet.
        (true, Some(&own), false, Value::Null),
        (true, None, true, Value::Null),
        (false, Some(&own), true, Value::Null),
        (false, None, false, Value::Null),
    ]
    .into_iter()
    .enumerate()
    {
        bulk::test_report(&rig.state, DELIVERY_MAC, lane, pinned.map(String::as_str));
        reads_carrier(&rig.state, reads);
        let moves = rig.agent.object_moves().len();
        let done = rig.deliver(&commit(n + 1)).await;
        assert_eq!(done.status, Status::Succeeded, "{n}: {:?}", done.error);
        let input = rig.mac.inputs().pop().unwrap();
        assert_eq!(input["carrier"], expected, "{n}");
        // Nothing else, such as a ticket, goes along.
        let mut members: Vec<_> = input.as_object().unwrap().keys().cloned().collect();
        members.sort();
        let known = ["bytes", "carrier", "object_key", "sha256"];
        let named = known
            .iter()
            .filter(|m| **m != "carrier" || expected != Value::Null);
        assert!(members.iter().eq(named), "{n}: {members:?}");
        assert_eq!(
            rig.agent.object_moves().len() > moves,
            expected == Value::Null
        );
        rig.assert_clean();
    }

    let before = (rig.agent.runs().len(), rig.agent.object_moves());
    let downloads = rig.downloads.load(Ordering::SeqCst);
    for (n, reads) in [(11, true), (12, false)] {
        bulk::test_report(&rig.state, DELIVERY_MAC, true, Some(&other));
        reads_carrier(&rig.state, reads);
        assert_refused(&rig.deliver(&commit(n)).await, bulk::PIN_MISMATCH);
    }
    let mut closed = rig.state.clone();
    closed.bulk.endpoint = None;
    let rig = Rig {
        state: closed,
        ..rig
    };
    rig.ready(true).await;
    assert_refused(&rig.deliver(&commit(13)).await, bulk::NO_ENDPOINT);
    assert_eq!(rig.downloads.load(Ordering::SeqCst), downloads);
    assert_eq!((rig.agent.runs().len(), rig.agent.object_moves()), before);
    // The closed lane is nothing to a Mac that would not get its archive over it.
    rig.ready(false).await;
    let done = rig.deliver(&commit(14)).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
}

/// A Mac that is pinned to an older build keeps the broker, though it has the lane and the Hub's key.
#[laravel::test(app = crate::app::testing)]
async fn a_mac_pinned_to_an_older_agent_never_gets_a_carrier(app: Application) {
    let rig = Rig::start(&app, AGENT_PINNED).await;
    rig.ready(false).await;
    let done = rig.run(rig.admit(COMMIT_A, AGENT_PINNED).await).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
    assert_eq!(rig.mac.carriers(), [Value::Null]);
    rig.assert_clean();

    // What an agent said that it can do ends with it: the older one comes back while the archive is on its way to the Hub.
    rig.ready(true).await;
    let (op, input) = rig.admit(COMMIT_B, AGENT_PINNED).await;
    let id = op.id;
    let state = rig.state.clone();
    let checked = operations::run_and_wait(&rig.state, op, move |_| async move {
        let node = DELIVERY_MAC;
        let carrier = delivery_carrier(&state, id, node, &input).await?;
        assert_eq!(carrier, Carrier::Bulk);
        reads_carrier(&state, false);
        let again = check_carrier(&state, id, node, &input, Some(carrier)).await;
        again.map(|carrier| json!(carrier))
    });
    assert_refused(&checked.await.unwrap(), ERROR_CARRIER_UNAVAILABLE);
    assert_eq!(rig.mac.inputs().len(), 1);
}

/// An interrupted transfer is tried again under a new order and a new object, on the carrier that the delivery began with, whatever
/// the Mac is ready for by then.
#[laravel::test(app = crate::app::testing)]
async fn a_retry_keeps_the_carrier_the_delivery_began_with(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    rig.ready(true).await;
    rig.mac.next(unavailable);
    let done = rig.deliver(COMMIT_A).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
    assert_eq!(rig.mac.carriers(), [json!("bulk"), json!("bulk")]);
    let inputs = rig.mac.inputs();
    assert_ne!(inputs[0]["object_key"], inputs[1]["object_key"]);
    assert_eq!(inputs[0]["sha256"], inputs[1]["sha256"]);
    assert_eq!(rig.agent.object_moves(), [""; 0]);
    rig.assert_clean();

    // The Mac is ready for the lane before the second try.
    rig.ready(false).await;
    rig.mac.next(|state| {
        reads_carrier(state, true);
        unavailable(state)
    });
    let done = rig.deliver(COMMIT_B).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
    assert_eq!(rig.mac.carriers()[2..], [Value::Null, Value::Null]);
    rig.assert_clean();

    // The Mac is not any more: the delivery ends, and the broker does not take over.
    let moves = rig.agent.object_moves();
    rig.mac.next(|state| {
        reads_carrier(state, false);
        unavailable(state)
    });
    let refused = rig.deliver(COMMIT_C).await;
    assert_refused(&refused, ERROR_CARRIER_UNAVAILABLE);
    assert_eq!(rig.mac.carriers()[4..], [json!("bulk")]);
    assert_eq!(rig.agent.object_moves(), moves);
    rig.assert_clean();
}

/// An archive that the Mac refuses for its content is not sent again, and one that the Hub refuses is never staged.
#[laravel::test(app = crate::app::testing)]
async fn an_archive_that_fails_its_check_ends_the_delivery_over_the_lane(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    rig.ready(true).await;
    rig.mac.next(|_| {
        let mismatch = "failed to download CI unsigned iOS archive: bulk.digest_mismatch: other";
        Err(ActionError::coded(error_code::EVIDENCE_INVALID, mismatch))
    });
    let refused = rig.deliver(COMMIT_A).await;
    assert_refused(&refused, error_code::EVIDENCE_INVALID);
    assert_eq!(rig.mac.carriers(), [json!("bulk")]);
    assert_eq!(rig.agent.object_moves(), [""; 0]);
    rig.assert_clean();
}

/// A replay after a lost answer, also by the next Hub process, is the same order for the same object. The archive waits for it
/// again.
#[laravel::test(app = crate::app::testing)]
async fn a_replay_is_the_same_order_on_the_same_carrier(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    // The Hub before this one sent the order and kept no carrier. The Mac could take the lane by now.
    let (op, input) = rig.admit(COMMIT_A, AGENT_FRESH).await;
    let sent = format!("{}.macos.ios-delivery.prepare-0", op.id);
    let nats = Some(presence::Transport::Nats);
    db::order_transports::pin(&sent, DELIVERY_MAC, nats)
        .await
        .unwrap();
    rig.ready(true).await;
    let done = rig.run((op, input)).await;
    assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
    assert_eq!(rig.mac.carriers(), [Value::Null]);
    assert_eq!(rig.agent.wire_orders()[0].order.id, sent);

    // The Hub stopped after it sent the order, and knows from its record what carried it.
    for (commit, carrier) in [(COMMIT_B, Carrier::Bulk), (COMMIT_C, Carrier::Nats)] {
        let (op, input) = rig.admit(commit, AGENT_FRESH).await;
        db::put_operation_step(op.id, STEP_CARRIER, &json!(carrier), Utc::now())
            .await
            .unwrap();
        let sent = format!("{}.macos.ios-delivery.prepare-0", op.id);
        db::order_transports::pin(&sent, DELIVERY_MAC, nats)
            .await
            .unwrap();
        let done = rig.run((op, input)).await;
        assert_eq!(done.status, Status::Succeeded, "{:?}", done.error);
        let named = rig.mac.carriers().pop().unwrap();
        let expected = (carrier == Carrier::Bulk).then_some("bulk");
        assert_eq!(named.as_str(), expected);
        let orders = rig.agent.wire_orders();
        assert!(orders.iter().any(|wire| wire.order.id == sent));
    }
    rig.assert_clean();
}

/// A cancelled delivery takes its archive back from the lane, also when its job is dropped before it could.
#[laravel::test(app = crate::app::testing)]
async fn a_cancelled_delivery_leaves_no_archive(app: Application) {
    let rig = Rig::start(&app, AGENT_FRESH).await;
    rig.ready(true).await;
    rig.agent.hold_kind(action::MACOS_IOS_DELIVERY);
    let admitted = rig.admit(COMMIT_A, AGENT_FRESH).await;
    let id = admitted.0.id;
    let (done, ()) = tokio::join!(rig.run(admitted), async {
        rig.agent.wait_for_held_receipt().await;
        let input = rig.mac.inputs().pop().unwrap();
        let (mac, key) = (rig.mac.id.get().unwrap(), input["object_key"].as_str());
        let kept = rig.state.artifacts.open(Place::In(mac), key.unwrap());
        assert!(kept.is_ok(), "the order runs");
        assert!(rig.state.operation_runs.request(id));
    });
    assert_eq!(done.error_code.as_deref(), Some(rpc::CANCELLED), "{done:?}");
    assert_eq!(rig.mac.carriers(), [json!("bulk")]);
    rig.assert_clean();

    let (mac, key) = (rig.mac.id.get().unwrap(), "ios-in-dropped-0001");
    let data = &mut &b"archive"[..];
    let (state, kind) = (&rig.state, Kind::IosDelivery);
    objects::stage_for_node(state, Carrier::Bulk, DELIVERY_MAC, key, kind, data, 99)
        .await
        .unwrap();
    assert!(state.artifacts.open(Place::In(mac), key).is_ok());
    let guard = StagingCleanupGuard {
        state: state.clone(),
        node: DELIVERY_MAC.into(),
        carrier: Carrier::Bulk,
        object: ObjectKey::parse(key),
    };
    let job = laravel::task::spawn(async move {
        let _guard = guard;
        std::future::pending::<()>().await;
    });
    tokio::task::yield_now().await;
    job.abort();
    crate::live_bus::eventually(async || state.artifacts.open(Place::In(mac), key).is_err()).await;
    assert_eq!(rig.agent.object_moves(), [""; 0]);
}
