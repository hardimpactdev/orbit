//! The move of an agent from its name to its identity, through a real `nats-server` with the Hub's own callout.

use async_nats::Client;
use nkeys::KeyPair;
use orbit_proto::identity::{client, side_client};
use orbit_proto::{action, object, seal::SealKey, stream, subject};
use serde_json::json;

use super::*;
use crate::bus::Bus;
use crate::db::node_wire::{Phase, test_legacy};
use crate::nats_auth::tests::{Live, keys};
use crate::operations;
use crate::presence::Transport;

const NODE: &str = "beast";
const PREFIX: &str = "alt";

/// A Hub with its callout on a broker of its own, and the node [`NODE`], whose agent is from before the identities.
struct Rig {
    live: Live,
    state: AppState,
    key: KeyPair,
    id: NodeId,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Rig {
    async fn start(app: &laravel::Application) -> Self {
        let live = Live::boot().await;
        let state = hub(app, &live).await;
        let key = KeyPair::new_user();
        crate::testing::ensure_node(NODE).await;
        db::set_nats_key(NODE, &key.public_key()).await.unwrap();
        db::record_seal_key(NODE, &SealKey::generate().public())
            .await
            .unwrap();
        test_legacy(NODE, None).await;
        let mut rig = Self {
            id: db::node_ids::require(NODE).await.unwrap(),
            live,
            state,
            key,
            tasks: Vec::new(),
        };
        rig.serve().await;
        rig
    }

    async fn serve(&mut self) {
        let callout = nats_auth::subscribe(&self.state.nats).await.unwrap();
        let state = self.state.clone();
        self.tasks.push(laravel::task::spawn(async move {
            let _ = nats_auth::serve(state, callout).await;
        }));
        let movers = start(&self.state).await.unwrap();
        self.tasks
            .push(laravel::task::spawn(serve(self.state.clone(), movers)));
    }

    /// The Hub stops, and another one starts on the same records and broker.
    async fn restart(&mut self, app: &laravel::Application) {
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
        self.state = hub(app, &self.live).await;
        self.serve().await;
    }

    /// The node's agent connects as `token` and calls itself `name`.
    async fn connect(&self, token: &str, name: String) -> Result<Client, async_nats::ConnectError> {
        async_nats::ConnectOptions::with_nkey(self.key.seed().unwrap())
            .custom_inbox_prefix(subject::inbox(token))
            .name(name)
            .connect(&self.live.url)
            .await
    }

    async fn as_name(&self) -> Result<Client, async_nats::ConnectError> {
        self.connect(NODE, client(NODE)).await
    }

    async fn as_identity(&self) -> Result<Client, async_nats::ConnectError> {
        let id = self.id.to_string();
        self.connect(&id, client(&id)).await
    }

    /// Asks for the node's identity as its agent does.
    async fn ask(&self, agent: &Client) -> Result<String, String> {
        let request = Request::new();
        let payload = serde_json::to_vec(&request).unwrap();
        let answer = agent
            .request(identity::subject(PREFIX, NODE), payload.into())
            .await
            .map_err(|error| error.to_string())?;
        match serde_json::from_slice(&answer.payload).unwrap() {
            Reply::Identity(identity) => {
                let hub = db::hub_key::public_key().await.unwrap();
                let hub = orbit_proto::bulk::parse_hub_key(&hub).unwrap();
                assert!(identity.verify(&hub, &request, NODE, &self.key.public_key()));
                Ok(identity.node_id)
            }
            Reply::Refused { code, .. } => Err(code),
        }
    }

    async fn wire(&self) -> (Option<String>, Option<Phase>) {
        let wire = records::of_id(self.id).await.unwrap().unwrap();
        (wire.legacy, wire.phase)
    }

    /// The users that have a connection to the broker now, but for the Hub's.
    async fn users(&self) -> Vec<String> {
        let connections = crate::presence::fetch_connz(&self.live.hub, 100).await;
        let users = connections.unwrap().into_iter().map(|(_, user, _, _)| user);
        users.filter(|user| user.starts_with("node-")).collect()
    }

    fn user(&self) -> String {
        format!("node-{}", self.id)
    }
}

async fn hub(app: &laravel::Application, live: &Live) -> AppState {
    let mut state = (*crate::testing::state(app).await).clone();
    state.nats = live.hub.clone();
    state.subject_prefix = PREFIX.into();
    state.nats_keys = Arc::new(keys());
    state.bus = Arc::new(Bus::new(live.hub.clone(), PREFIX));
    state.wires = Arc::default();
    state.presence = crate::presence::Presence::default();
    state.bus.setup().await.unwrap();
    state
}

fn refused<T>(result: Result<T, async_nats::ConnectError>) -> bool {
    result.is_err_and(|error| {
        matches!(
            error.kind(),
            async_nats::ConnectErrorKind::AuthorizationViolation
                | async_nats::ConnectErrorKind::Authentication
        )
    })
}

fn moving_back() -> (Option<String>, Option<Phase>) {
    (Some(NODE.into()), None)
}

const MOVED: (Option<String>, Option<Phase>) = (None, None);

#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_moves_to_its_identity_once_and_leaves_nothing(
    app: laravel::Application,
) {
    let rig = Rig::start(&app).await;
    let id = rig.id.to_string();
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let (former, side) = (
        rig.as_name().await.unwrap(),
        // Its other connection does not say whose it is.
        rig.connect(NODE, "orbit-agent model forwarder".into())
            .await
            .unwrap(),
    );
    // What the broker keeps under the name.
    rig.state.bus.ensure_node(NODE).await.unwrap();
    let states = crate::presence::bucket(&rig.live.hub, PREFIX)
        .await
        .unwrap();
    let putter = async_nats::jetstream::new(former.clone());
    let key = orbit_proto::kv::node_state_subject(PREFIX, NODE);
    orbit_proto::kv::put(&putter, key, b"{}".to_vec())
        .await
        .unwrap();
    crate::objects::ensure_out_bucket(&rig.state, NODE)
        .await
        .unwrap();

    assert_eq!(rig.ask(&former).await, Ok(id.clone()));
    assert_eq!(
        rig.wire().await,
        (Some(NODE.into()), Some(Phase::Migrating))
    );
    // It still has its name, and nobody sends anything new to that.
    let stalled = open_order(&rig.state, NODE).await.unwrap_err();
    assert_eq!(stalled.code(), MOVING);
    assert_eq!(rig.ask(&former).await, Ok(id.clone()), "asked again");

    let agent = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert_eq!(rig.users().await, [rig.user()]);
    let orders = js.get_stream(stream::orders(PREFIX)).await.unwrap();
    assert!(
        orders
            .consumer_info(stream::node_consumer(NODE))
            .await
            .is_err()
    );
    assert!(states.get(NODE).await.unwrap().is_none());
    let bucket = object::out_bucket(PREFIX, NODE);
    assert!(js.get_object_store(bucket).await.is_err());

    // Neither the sessions of the name nor new ones come back, however the client calls itself.
    drop((former, side));
    assert!(refused(rig.as_name().await));
    for name in [
        "orbit-agent model forwarder".to_owned(),
        format!("orbit-agent-{NODE}"),
        side_client(NODE, identity::WEBSOCKET_APPS),
        client(&NodeId::new().to_string()),
        "anything".into(),
        String::new(),
    ] {
        assert!(refused(rig.connect(&id, name.clone()).await), "{name}");
    }
    let side = side_client(&id, identity::FIREWALL_CONFIRMATION);
    rig.connect(&id, side).await.unwrap();

    // Its orders go to the identity, and its rights end there.
    assert_eq!(open_order(&rig.state, NODE).await.unwrap().token, id);
    agent
        .publish(subject::receipts(PREFIX, NODE), "x".into())
        .await
        .unwrap();
    agent
        .publish(identity::subject(PREFIX, &id), "x".into())
        .await
        .unwrap();
    agent.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let violations = rig.live.violations();
    for denied in [
        subject::receipts(PREFIX, NODE),
        identity::subject(PREFIX, &id),
    ] {
        assert!(
            violations.iter().any(|line| line.contains(&denied)),
            "{denied}: {violations:?}"
        );
    }
    let seed = rig.key.seed().unwrap();
    let log = std::fs::read_to_string(&rig.live.log).unwrap();
    assert!(!log.contains(&seed));
}

/// An agent that lost its identity before it stored it comes back under its name. Its other connections, which come and go by
/// themselves, say nothing about that.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_only_the_agent_itself_takes_a_move_back(app: laravel::Application) {
    let mut rig = Rig::start(&app).await;
    let agent = rig.as_name().await.unwrap();
    rig.ask(&agent).await.unwrap();
    let migrating = (Some(NODE.into()), Some(Phase::Migrating));
    for name in [
        "orbit-agent model forwarder".to_owned(),
        side_client(NODE, identity::WEBSOCKET_APPS),
    ] {
        rig.connect(NODE, name).await.unwrap();
        assert_eq!(rig.wire().await, migrating);
    }
    // Another Hub knows it too, and sends the name nothing either.
    rig.restart(&app).await;
    assert_eq!(rig.wire().await, migrating);
    let stalled = open_order(&rig.state, NODE).await.unwrap_err();
    assert_eq!(stalled.code(), MOVING);

    drop(agent);
    let agent = rig.as_name().await.unwrap();
    assert_eq!(rig.wire().await, moving_back());
    assert_eq!(open_order(&rig.state, NODE).await.unwrap().token, NODE);
    // And it moves the next time.
    rig.ask(&agent).await.unwrap();
    rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
}

/// While anything of the node is under way the agent keeps its name, and nothing is recorded.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_agent_with_work_keeps_its_name(app: laravel::Application) {
    let rig = Rig::start(&app).await;
    let agent = rig.as_name().await.unwrap();
    let busy = Err(identity::BUSY.to_owned());
    let stays = async |what: &str| {
        assert_eq!(rig.ask(&agent).await, busy, "{what}");
        assert_eq!(rig.wire().await, moving_back(), "{what}");
    };

    let held = rig.state.locks.try_claim_nodes([rig.id]).unwrap();
    stays("an Operation holds the node").await;
    drop(held);

    let order = open_order(&rig.state, NODE).await.unwrap();
    stays("an order is on its way").await;
    drop(order);

    // An Operation that sent the node an order over NATS, and has not ended.
    crate::testing::ensure_node("n1").await;
    let op = operations::record("n1", action::PING, json!({}))
        .await
        .unwrap();
    let step = operations::first_order_id(op.id, "ping");
    db::order_transports::pin(&step, NODE, Some(Transport::Nats))
        .await
        .unwrap();
    stays("an Operation is not over").await;
    db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")
        .unwrap()
        .bind(op.id.to_string())
        .statement()
        .await
        .unwrap();

    // An order that waits at the broker, also without anybody who waits for it.
    rig.state.bus.ensure_node(NODE).await.unwrap();
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let publish = js.publish(subject::orders(PREFIX, NODE), "order".into());
    publish.await.unwrap().await.unwrap();
    stays("an order waits").await;
    rig.state.bus.drop_orders(NODE).await.unwrap();

    // A chat that the extensions have not taken.
    let mut observations = js
        .get_stream(stream::conn_observations(PREFIX))
        .await
        .unwrap();
    let consumer: async_nats::jetstream::consumer::PullConsumer = observations
        .create_consumer(async_nats::jetstream::consumer::pull::Config {
            durable_name: Some(stream::HUB_CONN.into()),
            ack_policy: async_nats::jetstream::consumer::AckPolicy::Explicit,
            ..Default::default()
        })
        .await
        .unwrap();
    let observed = orbit_proto::conn::observation_subject(PREFIX, NODE);
    js.publish(observed, "chat".into())
        .await
        .unwrap()
        .await
        .unwrap();
    assert_eq!(observations.info().await.unwrap().state.messages, 1);
    stays("a chat waits").await;
    let mut taken = consumer.fetch().max_messages(1).messages().await.unwrap();
    let message = futures::StreamExt::next(&mut taken).await.unwrap().unwrap();
    message.double_ack().await.unwrap();

    assert_eq!(rig.ask(&agent).await, Ok(rig.id.to_string()));
}

/// Something of the name cannot be cleared. Neither the name nor the identity gets in then, also not through another Hub, and
/// the identity does once a later try clears it.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_nobody_gets_in_until_the_name_is_cleared(app: laravel::Application) {
    let mut rig = Rig::start(&app).await;
    let former = rig.as_name().await.unwrap();
    rig.ask(&former).await.unwrap();
    // The policy the agent holds counts further than what is committed under its identity.
    let policies = async_nats::jetstream::new(rig.live.hub.clone())
        .create_key_value(async_nats::jetstream::kv::Config {
            bucket: orbit_proto::egress::bucket(PREFIX),
            ..Default::default()
        })
        .await
        .unwrap();
    let policy = |revision: u64| {
        let policy = json!({"revision": revision, "origin": null, "instances": {}});
        serde_json::to_vec(&policy).unwrap()
    };
    policies
        .put(format!("state.{NODE}"), policy(7).into())
        .await
        .unwrap();
    policies.put(NODE, policy(7).into()).await.unwrap();

    let pending = (Some(NODE.into()), Some(Phase::CuttingOver));
    for restarted in [false, true] {
        if restarted {
            rig.restart(&app).await;
        }
        assert!(refused(rig.as_identity().await));
        assert_eq!(rig.wire().await, pending);
        assert!(refused(rig.as_name().await));
        assert_eq!(rig.wire().await, pending, "the name does not take it back");
        assert_eq!(rig.users().await, [""; 0], "its sessions ended first");
        let stalled = open_order(&rig.state, NODE).await.unwrap_err();
        assert_eq!(stalled.code(), MOVING);
    }

    policies
        .put(format!("state.{}", rig.id), policy(8).into())
        .await
        .unwrap();
    rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert!(policies.get(NODE).await.unwrap().is_none());
    assert!(
        policies
            .get(format!("state.{NODE}"))
            .await
            .unwrap()
            .is_none()
    );
}

/// However many connections of the agent come at once, as its name and as its identity: from the first one that gets in as the
/// identity on, none is left of the name, and none comes back.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_name_and_the_identity_never_overlap(app: laravel::Application) {
    let rig = Rig::start(&app).await;
    let agent = rig.as_name().await.unwrap();
    rig.ask(&agent).await.unwrap();
    let name = format!("node-{NODE}");
    let names = futures::future::join_all((0..12).map(|_| rig.as_name()));
    let identities = futures::future::join_all((0..6).map(|_| async {
        let agent = rig.as_identity().await;
        if agent.is_ok() {
            assert!(!rig.users().await.contains(&name), "both had a session");
        }
        agent
    }));
    let (names, identities) = tokio::join!(names, identities);
    assert!(identities.iter().any(Result::is_ok));
    drop(names);
    let last = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    let users = rig.users().await;
    assert!(users.iter().all(|user| *user == rig.user()), "{users:?}");
    assert!(refused(rig.as_name().await));
    drop(last);
}

/// The node stays online while its agent moves, over the one connection it has. The broker tells the end of the former one
/// under a name that is nobody's by then.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_node_is_online_over_its_present_connection_only(app: laravel::Application) {
    let rig = Rig::start(&app).await;
    let former = rig.as_name().await.unwrap();
    let presence = &rig.state.presence;
    crate::presence::start(&rig.state).await.unwrap();
    assert!(presence.is_online(NODE));
    let before = presence.connection(NODE);
    rig.ask(&former).await.unwrap();
    drop(former);

    let agent = rig.as_identity().await.unwrap();
    let moved = async {
        while presence.connection(NODE) == before || presence.connection_count(NODE) != 1 {
            assert!(presence.is_online(NODE));
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), moved)
        .await
        .expect("the former connection is gone and the present one counts");
    // It reports as its identity, and the Hub keeps the report under its name.
    let id = rig.id.to_string();
    let report = json!({
        "node": id, "observed_at": chrono::Utc::now(), "roles": {}, "tools": {}, "settings": "s",
    });
    let js = async_nats::jetstream::new(agent.clone());
    let own = orbit_proto::kv::node_state_subject(PREFIX, &id);
    orbit_proto::kv::put(&js, own, serde_json::to_vec(&report).unwrap())
        .await
        .unwrap();
    let reported = async {
        while rig.state.node_states.reported(NODE).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), reported)
        .await
        .expect("the report counts for the node");
    assert_eq!(rig.state.node_states.reported(NODE).unwrap().node, NODE);
    drop((agent, js));
    let left = async {
        while presence.connection(NODE).is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), left)
        .await
        .expect("no connection stays behind");
}

/// What an agent says of itself has its token, and the Hub keeps it under the node's name.
#[laravel::test(app = crate::testing::testing)]
async fn a_report_counts_for_the_node_whose_token_it_has(_app: laravel::Application) {
    let now = chrono::Utc::now();
    for name in ["moved", "other"] {
        db::insert_node(name, "h", &[], now).await.unwrap();
    }
    let report = |node: &str| -> orbit_proto::state::NodeState {
        let report =
            json!({"node": node, "observed_at": now, "roles": {}, "tools": {}, "settings": "s"});
        serde_json::from_value(report).unwrap()
    };
    let read = async |from: &str| {
        let read = crate::node_wire::own_report("moved", report(from));
        read.await.unwrap().map(|report| report.node)
    };
    let id = db::node_ids::require("moved").await.unwrap().to_string();
    let other = db::node_ids::require("other").await.unwrap().to_string();
    assert_eq!(read(&id).await.as_deref(), Some("moved"));
    for stranger in [&*other, "moved", "other"] {
        assert_eq!(read(stranger).await, None, "{stranger}");
    }
    db::node_wire::test_legacy("moved", None).await;
    assert_eq!(read("moved").await.as_deref(), Some("moved"));
    assert_eq!(read(&id).await, None);
    db::node_wire::test_legacy("moved", Some(Phase::CuttingOver)).await;
    for nobody in ["moved", &id] {
        assert_eq!(read(nobody).await, None, "{nobody}");
    }
}
