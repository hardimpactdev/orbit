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

    /// The Hub's tasks run anew, on the state as it is now.
    async fn serve_again(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
            let _ = task.await;
        }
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
    let stalled = hold(&rig.state, NODE).await.unwrap_err();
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
    assert_eq!(hold(&rig.state, NODE).await.unwrap().token, id);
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
    let stalled = hold(&rig.state, NODE).await.unwrap_err();
    assert_eq!(stalled.code(), MOVING);

    drop(agent);
    let agent = rig.as_name().await.unwrap();
    assert_eq!(rig.wire().await, moving_back());
    assert_eq!(hold(&rig.state, NODE).await.unwrap().token, NODE);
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

    let order = hold(&rig.state, NODE).await.unwrap();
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
        let stalled = hold(&rig.state, NODE).await.unwrap_err();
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

/// The node gets another name after its agent moved, and another node takes the former one. The agent's connection is the one it had,
/// each node's reports and departures are its own, and a Hub that starts anew finds it all the same.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_renamed_node_keeps_its_connection_and_shares_nothing(
    app: laravel::Application,
) {
    use futures::StreamExt as _;
    let mut rig = Rig::start(&app).await;
    let former = rig.as_name().await.unwrap();
    rig.ask(&former).await.unwrap();
    drop(former);
    let agent = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    crate::presence::start(&rig.state).await.unwrap();
    let presence = rig.state.presence.clone();
    let connection = presence.connection(NODE);
    assert!(connection.is_some());
    let own = rig.id.to_string();
    let subject = subject::rpc(PREFIX, &own);
    let mut calls = agent.subscribe(subject.clone()).await.unwrap();
    agent.flush().await.unwrap();

    let renaming = crate::node_rename::Renaming::begin(&rig.state).await;
    let id = rig.id;
    db::transaction(async move |_| renaming.rename(id, "studio").await)
        .await
        .unwrap();
    assert_eq!(presence.connection("studio"), connection);
    assert!(!presence.is_online(NODE));
    assert_eq!(rig.users().await, [rig.user()]);
    // What it may hear is what it could hear before, over the same connection.
    rig.live
        .hub
        .publish(subject, "still here".into())
        .await
        .unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(5), calls.next()).await;
    assert_eq!(&*heard.unwrap().unwrap().payload, b"still here");

    // Another node is called what this one was.
    let key = KeyPair::new_user();
    crate::testing::ensure_node(NODE).await;
    db::set_nats_key(NODE, &key.public_key()).await.unwrap();
    let other_id = db::node_ids::require(NODE).await.unwrap().to_string();
    assert_ne!(other_id, own);
    let dial = async |token: &str| {
        async_nats::ConnectOptions::with_nkey(key.seed().unwrap())
            .custom_inbox_prefix(subject::inbox(token))
            .name(client(token))
            .connect(&rig.live.url)
            .await
    };
    for token in [NODE, "studio", &own] {
        assert!(refused(dial(token).await), "{token}");
    }
    let other = dial(&other_id).await.unwrap();
    let until = async |what: &str, reached: &dyn Fn() -> bool| {
        let wait = async {
            while !reached() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(5), wait).await;
        ended.unwrap_or_else(|_| panic!("{what}"));
    };
    until("the other node is online", &|| presence.is_online(NODE)).await;
    assert_eq!(presence.connection("studio"), connection);
    for (client, id) in [(&agent, &own), (&other, &other_id)] {
        let report = json!({
            "node": id, "observed_at": chrono::Utc::now(), "roles": {}, "tools": {}, "settings": id,
        });
        let js = async_nats::jetstream::new(client.clone());
        let place = orbit_proto::kv::node_state_subject(PREFIX, id);
        orbit_proto::kv::put(&js, place, serde_json::to_vec(&report).unwrap())
            .await
            .unwrap();
    }
    let said = |node: &str| {
        rig.state
            .node_states
            .reported(node)
            .map(|state| state.settings)
    };
    until("each reported", &|| {
        said("studio").as_ref() == Some(&own) && said(NODE).as_ref() == Some(&other_id)
    })
    .await;

    // The one that has the name goes, and then the one that had it.
    drop((other, calls));
    until("the other node left", &|| {
        presence.connection(NODE).is_none()
    })
    .await;
    assert_eq!(presence.connection("studio"), connection);
    rig.restart(&app).await;
    crate::presence::start(&rig.state).await.unwrap();
    let presence = &rig.state.presence;
    assert_eq!(presence.connection("studio"), connection);
    drop(agent);
    until("the renamed node left", &|| {
        presence.connection("studio").is_none()
    })
    .await;
    let log = std::fs::read_to_string(&rig.live.log).unwrap();
    assert!(
        ![rig.key.seed(), key.seed()]
            .iter()
            .any(|seed| log.contains(seed.as_ref().unwrap()))
    );
}

/// The state that comes with an answer counts for the node only under who that is on the transport of the answer.
#[test]
fn an_answer_brings_the_state_of_its_own_node_only() {
    let id = NodeId::new().to_string();
    let read = |wire: &str, about: &str| {
        let output = json!({"roles": {}, "state": {"node": about, "tools": {}}});
        let mut result = ActionResult::success(uuid::Uuid::nil(), output);
        own_state(NODE, wire, &mut result);
        assert_eq!(result.output["roles"], json!({}));
        result.output["state"]["node"].as_str().map(str::to_owned)
    };
    // On NATS under the name from before, and on the message bus, or later on NATS too, under the identity. Never either for
    // the other.
    for (wire, other) in [("former", &*id), (&*id, "former")] {
        assert_eq!(read(wire, wire).as_deref(), Some(NODE));
        for stranger in [other, NODE, "stranger"] {
            assert_eq!(read(wire, stranger), None, "{stranger} for {wire}");
        }
    }
    // What is no node's state stays as it is.
    let mut result = ActionResult::success(uuid::Uuid::nil(), json!({"state": "running"}));
    own_state(NODE, &id, &mut result);
    assert_eq!(result.output, json!({"state": "running"}));
}

/// The node's agent reads object `name` as `token` through the Hub's relay.
async fn read(agent: &Client, token: &str, name: &str) -> Vec<u8> {
    let mut object = object::Reader::new(agent.clone(), PREFIX, token, name);
    let mut all = Vec::new();
    while let Some(chunk) = object.next().await.unwrap() {
        all.extend_from_slice(&chunk);
    }
    all
}

/// An input for an order to come is never lost to the move of its node, however the agent comes to move: it asks first, or it stored
/// its identity before and simply comes as that. The uploads that are under way go on, and so does what is stored while the node moves.
/// The agent then reads all of it as its identity.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_what_is_stored_for_an_order_outlives_the_move(app: laravel::Application) {
    use tokio::io::AsyncWriteExt as _;

    use crate::bulk::{Carrier, Kind};
    use crate::objects::{Place, stage_for_node};

    for asks in [true, false] {
        let app = if asks {
            app.clone()
        } else {
            crate::testing::testing()
        };
        app.scope(async || {
            let rig = Rig::start(&app).await;
            laravel::task::spawn(crate::objects::serve(rig.live.hub.clone(), PREFIX.into()));
            let former = rig.as_name().await.unwrap();
            let state = &rig.state;
            let store = async |carrier, name: &'static str, data: &mut tokio::io::DuplexStream| {
                stage_for_node(state, carrier, NODE, name, Kind::DatabaseDump, data, 99).await
            };
            let pipe = async |text: &'static [u8]| {
                let (data, mut sends) = tokio::io::duplex(64);
                sends.write_all(text).await.unwrap();
                (data, sends)
            };
            let (mut disk, mut to_disk) = pipe(b"first ").await;
            let (mut nats, mut to_nats) = pipe(b"first ").await;
            let (mut later, to_later) = pipe(b"later").await;
            drop(to_later);
            let moves = async {
                // Both uploads are under way, and wait for their second half.
                let under_way = async {
                    let js = async_nats::jetstream::new(rig.live.hub.clone());
                    let bucket = in_bucket(state, NODE).await.unwrap();
                    while js.get_object_store(&bucket).await.is_err() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                let limit = Duration::from_secs(10);
                tokio::time::timeout(limit, under_way)
                    .await
                    .expect("the upload begins");
                let stored_meanwhile = if asks {
                    assert!(rig.ask(&former).await.is_ok(), "nothing goes to the name");
                    assert_eq!(rig.wire().await.1, Some(Phase::Migrating));
                    Some(
                        store(Carrier::Nats, "dump-00003", &mut later)
                            .await
                            .unwrap(),
                    )
                } else {
                    None
                };
                let agent = rig.as_identity().await.unwrap();
                assert_eq!(rig.wire().await, MOVED);
                for sends in [&mut to_disk, &mut to_nats] {
                    sends.write_all(b"second").await.unwrap();
                    sends.shutdown().await.unwrap();
                }
                (agent, stored_meanwhile)
            };
            let (disk, nats, (agent, stored_meanwhile)) = tokio::join!(
                store(Carrier::Bulk, "dump-00001", &mut disk),
                store(Carrier::Nats, "dump-00002", &mut nats),
                moves
            );
            assert_eq!((disk.unwrap().bytes, nats.unwrap().bytes), (12, 12));

            let id = rig.id.to_string();
            let (_, stored) = state.artifacts.open(Place::In(&id), "dump-00001").unwrap();
            assert_eq!(stored.bytes, 12);
            assert_eq!(read(&agent, &id, "dump-00002").await, b"first second");
            if stored_meanwhile.is_some() {
                assert_eq!(read(&agent, &id, "dump-00003").await, b"later");
            }
            // The order that names them goes to the identity.
            assert_eq!(hold(state, NODE).await.unwrap().token, id);
        })
        .await;
    }
}

/// The object `name` with `text`, stored for the node as a Hub from before the identities did it.
async fn stored_by_the_hub_before(rig: &Rig, name: &str, text: &[u8]) {
    let bucket = object::in_bucket(PREFIX, NODE);
    crate::objects::put_in(&rig.live.hub, bucket, name, &mut &text[..])
        .await
        .unwrap();
}

/// What the Hub before finds of that when it comes back: it looks nowhere else.
async fn found_by_the_hub_before(rig: &Rig, name: &str) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt as _;

    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let store = js
        .get_object_store(object::in_bucket(PREFIX, NODE))
        .await
        .ok()?;
    let mut text = Vec::new();
    store
        .get(name)
        .await
        .ok()?
        .read_to_end(&mut text)
        .await
        .unwrap();
    Some(text)
}

/// More than one window of the relay.
fn large() -> Vec<u8> {
    (0..6_000_000u32).map(|i| (i % 251) as u8).collect()
}

async fn eventually(what: &str, mut reached: impl AsyncFnMut() -> bool) {
    let wait = async {
        while !reached().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let ended = tokio::time::timeout(Duration::from_secs(20), wait).await;
    ended.unwrap_or_else(|_| panic!("{what}"));
}

/// What a Hub from before the identities stored for a node stays where it is while the node has its name. The agent reads it whole over
/// NATS and over the message bus, and the Hub finds its files, also when the broker cannot say at first what it has: nobody hears that
/// an object is missing because of that. Once the node is its identity, everything is there, and nothing under the name.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_what_an_earlier_hub_stored_is_found_before_and_after_the_move(
    app: laravel::Application,
) {
    use crate::bulk::Kind;
    use crate::objects::Place;

    let rig = Rig::start(&app).await;
    let store = &rig.state.artifacts;
    let id = rig.id.to_string();
    let data = &mut &b"dump"[..];
    let put = store.put(Place::In(NODE), "dump-1", Kind::DatabaseDump, data, 9);
    put.await.unwrap();
    store
        .expect(NODE, "bundle-1", Kind::TaskBundle, 9, false)
        .unwrap();
    crate::bulk::know_names(&rig.state).await.unwrap();
    let large = large();
    stored_by_the_hub_before(&rig, "copy-0001", &large).await;
    stored_by_the_hub_before(&rig, "gone-0001", b"x").await;
    crate::objects::delete(&rig.state, Place::In(NODE), "gone-0001").await;
    assert_eq!(found_by_the_hub_before(&rig, "gone-0001").await, None);

    laravel::task::spawn(crate::objects::serve(rig.live.hub.clone(), PREFIX.into()));
    let former = rig.as_name().await.unwrap();
    // Metadata that the relay cannot read, for less than a second.
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let bucket = object::in_bucket(PREFIX, NODE);
    let garbled = js.publish(
        object::meta_subject(&bucket, "copy-0001"),
        "no metadata".into(),
    );
    let garbled = garbled.await.unwrap().await.unwrap().sequence;
    let recovers = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let stream = js.get_stream(format!("OBJ_{bucket}")).await.unwrap();
        stream.delete_message(garbled).await.unwrap();
    };
    let (whole, ()) = tokio::join!(read(&former, NODE, "copy-0001"), recovers);
    assert!(whole == large, "{} of {} bytes", whole.len(), large.len());

    // On the bus the node is its identity already, and asks chunk by chunk.
    let mut over_bus = Vec::new();
    crate::objects::answer_nodes(&rig.state, |_, _, _| {
        Box::pin(async { orbit_proto::github_credentials::Reply::Unavailable })
    });
    let mut after = 0;
    loop {
        let request = json!({"name": "copy-0001", "after": after}).to_string();
        let asked = rig
            .state
            .asks
            .test_ask(orbit_proto::ask::OBJECT, NODE, request);
        let chunk = object::BusChunk::decode(&asked.await.unwrap()).unwrap();
        let Some(chunk) = chunk else { break };
        after = chunk.seq;
        over_bus.extend_from_slice(&chunk.bytes);
    }
    assert!(
        over_bus == large,
        "{} of {} bytes",
        over_bus.len(),
        large.len()
    );
    assert!(store.open(Place::In(&id), "dump-1").is_ok());
    assert!(store.expected(&id, "bundle-1").is_ok());
    let used = store.expect(&id, "bundle-1", Kind::TaskBundle, 9, false);
    assert!(used.is_err(), "the name of that upload is taken");
    assert_eq!(
        found_by_the_hub_before(&rig, "copy-0001").await.unwrap(),
        large
    );

    // An order may still come for it, so the agent stays. One that has its identity from before moves, and nothing gets lost.
    assert_eq!(rig.ask(&former).await, Err(identity::BUSY.to_owned()));
    let agent = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert!(read(&agent, &id, "copy-0001").await == large);
    assert!(js.get_object_store(&bucket).await.is_err());
    assert!(store.open(Place::In(&id), "dump-1").is_ok());
    assert!(store.expected(&id, "bundle-1").is_ok());
    for side in ["in", "out"] {
        assert!(!store.test_root().join(side).join(NODE).exists());
    }
}

/// The objects under the name take as long as they take: longer than an agent waits for its admission, than a start of the Hub may
/// take, and through a restart of the Hub. Nobody is the node meanwhile. The one task goes on whoever gives up, and copies nothing twice.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_long_way_to_the_identity_goes_on_between_the_tries(app: laravel::Application) {
    let mut rig = Rig::start(&app).await;
    laravel::task::spawn(crate::objects::serve(rig.live.hub.clone(), PREFIX.into()));
    let (id, large) = (rig.id.to_string(), large());
    stored_by_the_hub_before(&rig, "copy-0001", &large).await;
    stored_by_the_hub_before(&rig, "copy-0002", b"two").await;
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let (from, to) = (
        object::in_bucket(PREFIX, NODE),
        object::in_bucket(PREFIX, &id),
    );
    // One that arrived whole before, and must not go again.
    crate::objects::put_in(&rig.live.hub, to.clone(), "copy-0002", &mut &b"two"[..])
        .await
        .unwrap();
    let before = js
        .get_object_store(&to)
        .await
        .unwrap()
        .info("copy-0002")
        .await
        .unwrap();

    let pending = (Some(NODE.into()), Some(Phase::CuttingOver));
    for restarted in [false, true] {
        if restarted {
            rig.restart(&app).await;
            rig.state.wires.test_slow.send_replace(true);
            laravel::task::spawn(resume(rig.state.clone()));
            let state = rig.state.clone();
            eventually("the start goes on with it", async || {
                !state.wires.carried().is_empty()
            })
            .await;
        }
        rig.state.wires.test_slow.send_replace(true);
        for _ in 0..2 {
            let began = Instant::now();
            assert!(refused(rig.as_identity().await), "it is still on its way");
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "the broker waits no longer"
            );
            assert_eq!(rig.wire().await, pending);
            assert!(refused(rig.as_name().await));
            assert_eq!(rig.users().await, [""; 0]);
            assert_eq!(rig.state.wires.carried().len(), 1);
        }
        assert!(found_by_the_hub_before(&rig, "copy-0001").await.unwrap() == large);
    }
    // An order for the node waits longer than it does for a move.
    let state = rig.state.clone();
    let order = laravel::task::spawn(async move {
        let held = hold(&state, NODE).await;
        held.map(|held| held.token.clone())
    });
    tokio::time::sleep(MOVE + Duration::from_secs(1)).await;
    assert!(!order.is_finished(), "what it is about is on its way");
    // Nobody asks while that arrives.
    rig.state.wires.test_slow.send_replace(false);
    let gone = async || js.get_object_store(&from).await.is_err();
    eventually("the task ends by itself", gone).await;
    assert_eq!(rig.wire().await, pending);
    let agent = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert_eq!(order.await.unwrap().unwrap(), id);
    assert!(read(&agent, &id, "copy-0001").await == large);
    let after = js
        .get_object_store(&to)
        .await
        .unwrap()
        .info("copy-0002")
        .await
        .unwrap();
    assert_eq!(
        (after.nuid, after.modified),
        (before.nuid, before.modified),
        "it was not copied again"
    );
}

/// While the release can still switch back, this Hub leaves everything as the one before needs it: no agent moves, nothing leaves the
/// place where the other looks, and nothing is stored where it would not. Once the release stays, all of that goes on.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_hub_that_may_give_way_takes_nothing_from_the_one_before(
    app: laravel::Application,
) {
    use crate::bulk::{Carrier, Kind};
    use crate::objects::{Place, stage_for_node};

    let rig = Rig::start(&app).await;
    laravel::task::spawn(crate::objects::serve(rig.live.hub.clone(), PREFIX.into()));
    let (state, id) = (&rig.state, rig.id.to_string());
    let store = &state.artifacts;
    state.wires.stand_by();
    laravel::task::spawn(resume(state.clone()));
    let large = large();
    stored_by_the_hub_before(&rig, "copy-0001", &large).await;
    let data = &mut &b"dump"[..];
    let put = store.put(Place::In(NODE), "dump-1", Kind::DatabaseDump, data, 9);
    put.await.unwrap();
    crate::bulk::know_names(state).await.unwrap();

    let former = rig.as_name().await.unwrap();
    assert_eq!(rig.ask(&former).await, Err(identity::BUSY.to_owned()));
    assert!(
        refused(rig.as_identity().await),
        "also an agent that has its identity from before"
    );
    assert_eq!(rig.wire().await, moving_back(), "nothing began");
    // Its orders go on, and find what they are about.
    assert!(read(&former, NODE, "copy-0001").await == large);
    assert!(store.open(Place::In(&id), "dump-1").is_ok());
    let (mut nats, mut disk) = (&b"new"[..], &b"new"[..]);
    let kind = Kind::DatabaseDump;
    let mut stages = Box::pin(async {
        tokio::join!(
            stage_for_node(state, Carrier::Nats, NODE, "later-0001", kind, &mut nats, 9),
            stage_for_node(state, Carrier::Bulk, NODE, "later-0002", kind, &mut disk, 9),
        )
    });
    let waits = tokio::time::timeout(Duration::from_millis(500), &mut stages).await;
    assert!(waits.is_err(), "the other Hub would not find it");

    // What the Hub before this one finds if it comes back now.
    let root = store.test_root();
    assert!(found_by_the_hub_before(&rig, "copy-0001").await.unwrap() == large);
    assert_eq!(
        std::fs::read(root.join("in").join(NODE).join("dump-1/data")).unwrap(),
        b"dump"
    );
    assert!(!root.join("in").join(&id).exists());
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    assert!(
        js.get_object_store(object::in_bucket(PREFIX, &id))
            .await
            .is_err()
    );
    assert_eq!(
        rig.users().await,
        ["node-beast"],
        "its agent is still itself"
    );

    state.wires.stay();
    let (nats, disk) = stages.await;
    assert_eq!((nats.unwrap().bytes, disk.unwrap().bytes), (3, 3));
    let agent = rig.as_identity().await.unwrap();
    assert_eq!(
        (rig.wire().await, rig.users().await),
        (MOVED, vec![rig.user()])
    );
    assert!(read(&agent, &id, "copy-0001").await == large);
    assert_eq!(read(&agent, &id, "later-0001").await, b"new");
    for name in ["dump-1", "later-0002"] {
        assert!(store.open(Place::In(&id), name).is_ok(), "{name}");
    }
    assert!(!root.join("in").join(NODE).exists());
    assert_eq!(found_by_the_hub_before(&rig, "copy-0001").await, None);
}

/// What cannot be taken from the name keeps the move back: neither the name nor the identity gets in, whoever asks and however often the
/// Hub starts, until it can be. Then the next try finishes.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_artifact_that_stays_under_the_name_keeps_the_move_back(
    app: laravel::Application,
) {
    use crate::bulk::Kind;
    use crate::objects::Place;

    let mut rig = Rig::start(&app).await;
    let store = rig.state.artifacts.clone();
    let id = rig.id.to_string();
    let data = &mut &b"dump"[..];
    let put = store.put(Place::In(NODE), "dump-1", Kind::DatabaseDump, data, 9);
    put.await.unwrap();
    store
        .expect(NODE, "bundle-1", Kind::TaskBundle, 9, false)
        .unwrap();
    // A file where the uploads of the identity belong: the downloads move, and the uploads cannot.
    let root = store.test_root().to_owned();
    std::fs::write(root.join("out").join(&id), b"in the way").unwrap();
    let former = rig.as_name().await.unwrap();
    rig.ask(&former).await.unwrap();

    let pending = (Some(NODE.into()), Some(Phase::CuttingOver));
    for restarted in [false, true] {
        if restarted {
            rig.restart(&app).await;
            rig.state.artifacts = store.clone();
            rig.serve_again().await;
        }
        assert!(refused(rig.as_identity().await));
        assert_eq!(rig.wire().await, pending);
        assert!(refused(rig.as_name().await));
        assert_eq!(rig.users().await, [""; 0], "nobody holds a JWT");
        assert!(root.join("out").join(NODE).exists());
        assert!(
            store.open(Place::In(&id), "dump-1").is_ok(),
            "it is found meanwhile"
        );
    }

    std::fs::remove_file(root.join("out").join(&id)).unwrap();
    rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert!(store.open(Place::In(&id), "dump-1").is_ok());
    assert!(store.expected(&id, "bundle-1").is_ok());
    for side in ["in", "out"] {
        assert!(!root.join(side).join(NODE).exists());
    }
}

/// The lane runs on through a move, also one whose last write to the records fails and is repeated. It knew the node by its name, and
/// from the move on by its identity only: fresh tickets both ways work at once, with nothing else asked or started anew, and one that
/// names the former name opens nothing.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_running_lane_follows_a_move_that_was_repeated(app: laravel::Application) {
    use orbit_proto::bulk::Direction;

    use crate::bulk::{Settings, tests as lane};

    let mut rig = Rig::start(&app).await;
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    rig.state.bulk = Settings {
        listen: address,
        endpoint: Some(address),
    };
    rig.serve_again().await;
    let (state, id) = (rig.state.clone(), rig.id.to_string());
    laravel::task::spawn(crate::bulk::serve(state.clone()));
    let open = async {
        while tokio::net::TcpStream::connect(address).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(30), open)
        .await
        .unwrap();

    let (key, certificate, root) = lane::certified_as(&state, NODE, &id).await;
    let named = key.certified(&certificate, &root).unwrap();
    lane::moves_both_ways_as(&state, (NODE, &id), &named, "0001").await;
    let data = &mut &b"dump"[..];
    let place = crate::objects::Place::In(&id);
    let kind = crate::bulk::Kind::DatabaseDump;
    let kept = state
        .artifacts
        .put(place, "dump-kept", kind, data, 9)
        .await
        .unwrap();
    let old = lane::hub_ticket_for(&state, (NODE, &id), "dump-kept", Direction::Download).await;

    let former = rig.as_name().await.unwrap();
    rig.ask(&former).await.unwrap();
    let fails = "CREATE TRIGGER synthetic_failure BEFORE UPDATE OF legacy_wire_name ON nodes
                 WHEN NEW.legacy_wire_name IS NULL BEGIN SELECT RAISE(ABORT, 'synthetic'); END";
    db::sql(fails).unwrap().statement().await.unwrap();
    assert!(refused(rig.as_identity().await));
    assert_eq!(
        rig.wire().await,
        (Some(NODE.into()), Some(Phase::CuttingOver))
    );
    db::sql("DROP TRIGGER synthetic_failure")
        .unwrap()
        .statement()
        .await
        .unwrap();
    rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);

    let (key, certificate, root) = lane::certified_as(&state, &id, &id).await;
    let present = key.certified(&certificate, &root).unwrap();
    lane::moves_both_ways_as(&state, (&id, &id), &present, "0002").await;
    let dir = tempfile::tempdir().unwrap();
    let shelf = orbit_bulk::staging::Shelf::new(dir.path().to_owned());
    let sink = shelf.incoming("dump-kept", kept.clone()).unwrap();
    let me = orbit_bulk::identity::Principal::Node(NODE.into());
    let pulled = orbit_bulk::lane::pull(&old, &me, &kept, &named, sink);
    let pulled = tokio::time::timeout(Duration::from_secs(20), pulled)
        .await
        .unwrap();
    assert!(pulled.is_err(), "the former name opens nothing");
    for side in ["in", "out"] {
        assert!(!state.artifacts.test_root().join(side).join(NODE).exists());
    }
}

/// One chunk of `copy-0001` that the node reads over the message bus, from the place `after` on.
async fn over_bus(rig: &Rig, after: u64) -> Result<Option<object::BusChunk>, String> {
    let request = json!({"name": "copy-0001", "after": after}).to_string();
    let asked = rig
        .state
        .asks
        .test_ask(orbit_proto::ask::OBJECT, NODE, request);
    let answer = asked.await.map_err(|failure| format!("{failure:?}"))?;
    Ok(object::BusChunk::decode(&answer).unwrap())
}

/// The object `copy-0001` from the place `after` on to its end, added to `text`.
async fn rest_over_bus(rig: &Rig, mut after: u64, text: &mut Vec<u8>) {
    while let Some(chunk) = over_bus(rig, after).await.unwrap() {
        assert!(chunk.seq > after, "a read only goes on");
        after = chunk.seq;
        text.extend_from_slice(&chunk.bytes);
    }
}

/// An order on the message bus is half through an object under the node's name while the object goes to the identity, where the same
/// sequences are other chunks of it. `ahead` and `ahead_of_copy` objects came before it in the two buckets.
async fn a_read_goes_on(app: &laravel::Application, ahead: usize, ahead_of_copy: usize) {
    let rig = Rig::start(app).await;
    laravel::task::spawn(crate::objects::serve(rig.live.hub.clone(), PREFIX.into()));
    crate::objects::answer_nodes(&rig.state, |_, _, _| {
        Box::pin(async { orbit_proto::github_credentials::Reply::Unavailable })
    });
    let (id, large) = (rig.id.to_string(), large());
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let (from, to) = (
        object::in_bucket(PREFIX, NODE),
        object::in_bucket(PREFIX, &id),
    );
    for (bucket, ahead) in [(&from, ahead), (&to, ahead_of_copy)] {
        for n in 0..ahead {
            let (name, bucket) = (format!("early-{n:04}"), bucket.clone());
            crate::objects::put_in(&rig.live.hub, bucket, &name, &mut &b"x"[..])
                .await
                .unwrap();
        }
    }
    for n in 0..ahead {
        let store = js.get_object_store(&from).await.unwrap();
        store.delete(format!("early-{n:04}")).await.unwrap();
    }
    stored_by_the_hub_before(&rig, "copy-0001", &large).await;

    let order = format!("firewall-{}", uuid::Uuid::new_v4());
    let bus = Some(Transport::Bus);
    db::order_transports::pin(&order, NODE, bus).await.unwrap();
    let until = chrono::Utc::now() + chrono::Duration::minutes(5);
    db::order_transports::begin(&order, NODE, "firewall", until, false)
        .await
        .unwrap();
    let (mut text, mut after) = (Vec::new(), 0);
    for _ in 0..4 {
        let chunk = over_bus(&rig, after).await.unwrap().unwrap();
        after = chunk.seq;
        text.extend_from_slice(&chunk.bytes);
    }

    assert!(refused(rig.as_identity().await), "an order is under way");
    let copied = async || {
        let Ok(store) = js.get_object_store(&to).await else {
            return false;
        };
        store.info("copy-0001").await.is_ok()
    };
    eventually("the copy ends", copied).await;
    // The place is one of a chunk in either bucket, and not of the same one.
    let mut chunk_at = Vec::new();
    for bucket in [&from, &to] {
        let store = js.get_object_store(bucket).await.unwrap();
        let info = store.info("copy-0001").await.unwrap();
        let stream = js.get_stream(format!("OBJ_{bucket}")).await.unwrap();
        let message = stream.direct_get(after).await.unwrap();
        let chunks = object::chunk_subject(bucket, &info.nuid);
        assert_eq!(message.subject.as_str(), chunks);
        chunk_at.push(message.payload);
    }
    assert!(chunk_at[0] != chunk_at[1]);

    // Another read begins now, and is half through when the name's bucket goes.
    let late = over_bus(&rig, 0).await.unwrap().unwrap();
    rest_over_bus(&rig, after, &mut text).await;
    assert!(text == large, "{} of {} bytes", text.len(), large.len());
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        js.get_object_store(&from).await.is_ok(),
        "the order is open"
    );
    assert!(refused(rig.as_identity().await));

    db::order_transports::ended(&order, NODE, None)
        .await
        .unwrap();
    let gone = async || js.get_object_store(&from).await.is_err();
    eventually("nothing holds the bucket of the name", gone).await;
    let mut text = late.bytes.to_vec();
    rest_over_bus(&rig, late.seq, &mut text).await;
    assert!(text == large, "{} of {} bytes", text.len(), large.len());

    let agent = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    // A place in a bucket that is gone is nowhere, and never a place in the other one.
    let lost = over_bus(&rig, after).await.unwrap_err();
    assert!(lost.contains(object::BUS_MISSING), "{lost}");
    assert!(read(&agent, &id, "copy-0001").await == large);
}

#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_read_goes_on_while_its_object_moves_to_earlier_places(
    app: laravel::Application,
) {
    a_read_goes_on(&app, 1, 0).await;
}

#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_read_goes_on_while_its_object_moves_to_later_places(
    app: laravel::Application,
) {
    a_read_goes_on(&app, 0, 1).await;
}

/// An object that is deleted while the task is about to copy it is gone for the identity too, and holds nothing up.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_an_object_deleted_on_its_way_does_not_come_back(app: laravel::Application) {
    let rig = Rig::start(&app).await;
    let id = rig.id.to_string();
    stored_by_the_hub_before(&rig, "gone-0001", &large()).await;
    stored_by_the_hub_before(&rig, "stay-0001", b"stay").await;
    rig.state.wires.test_slow.send_replace(true);
    assert!(refused(rig.as_identity().await), "it is still on its way");
    crate::objects::delete_present(&rig.state, crate::objects::Place::In(NODE), "gone-0001").await;
    rig.state.wires.test_slow.send_replace(false);
    let js = async_nats::jetstream::new(rig.live.hub.clone());
    let from = object::in_bucket(PREFIX, NODE);
    let gone = async || js.get_object_store(&from).await.is_err();
    eventually("the same task ends", gone).await;
    let to = js.get_object_store(object::in_bucket(PREFIX, &id)).await;
    let to = to.unwrap();
    assert!(!to.info("gone-0001").await.is_ok_and(|info| !info.deleted));
    assert!(to.info("stay-0001").await.is_ok_and(|info| !info.deleted));
}

/// The agent that is `token` on NATS takes its orders to publish logs and answers each; `lists` gets the streams of each.
async fn takes_logs(client: Client, token: String, key: Arc<SealKey>, lists: Lists) {
    use futures::StreamExt as _;

    let js = async_nats::jetstream::new(client);
    let consumer: async_nats::jetstream::consumer::PullConsumer = js
        .get_consumer_from_stream(stream::node_consumer(&token), stream::orders(PREFIX))
        .await
        .unwrap();
    let mut orders = consumer.messages().await.unwrap();
    while let Some(Ok(message)) = orders.next().await {
        let order: orbit_proto::Order = serde_json::from_slice(&message.payload).unwrap();
        assert_eq!(order.kind, action::LOG_STREAMS_APPLY);
        let list = order.open(&token, &key).unwrap()["streams"].take();
        let ids = list.as_array().unwrap().iter();
        let ids = ids.map(|stream| stream["id"].as_str().unwrap().to_owned());
        lists.lock().unwrap().push(ids.collect());
        let receipt = orbit_proto::Receipt {
            order: order.id,
            result: ActionResult::success(uuid::Uuid::nil(), json!({})),
        };
        let receipt = serde_json::to_vec(&receipt).unwrap();
        let stored = js.publish(subject::receipts(PREFIX, &token), receipt.into());
        stored.await.unwrap().await.unwrap();
        message.double_ack().await.unwrap();
    }
}

type Lists = Arc<Mutex<Vec<Vec<String>>>>;

/// The agent that is `token` publishes the line `text` of `stream`.
async fn publishes(client: &Client, token: &str, stream: &str, text: &str) {
    let frame = json!({"event": "log.lines", "data": {"stream": stream, "lines": [text]}});
    let subject = subject::log_stream(PREFIX, token, stream);
    client
        .publish(subject, frame.to_string().into())
        .await
        .unwrap();
    client.flush().await.unwrap();
}

/// The next frame of an open HTTP response; none at its end.
async fn next_frame(log: &mut axum::body::BodyDataStream) -> Option<serde_json::Value> {
    let next = tokio::time::timeout(Duration::from_secs(10), futures::StreamExt::next(log));
    let line = next.await.expect("a frame, or the end")?;
    Some(serde_json::from_slice(&line.unwrap()).unwrap())
}

/// A live log is open while its node's agent moves to the identity, between two renewals and without a message bus. It ends as soon as
/// the name is worth nothing, nobody renews it any more, and the next one opens under the identity. Another node's goes on.
#[laravel::test(app = crate::testing::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_a_live_log_ends_when_its_node_moves_to_its_identity(app: laravel::Application) {
    const OTHER: &str = "other";
    let rig = Rig::start(&app).await;
    let (state, id) = (&rig.state, rig.id.to_string());
    let receipts = state.bus.setup().await.unwrap();
    let bus = Arc::clone(&state.bus);
    laravel::task::spawn(async move {
        let keep = |_| async { crate::bus::ReceiptFate::Keep };
        let _ = bus.route_receipts(receipts, keep).await;
    });
    let seal = Arc::new(SealKey::generate());
    let other_key = KeyPair::new_user();
    crate::testing::ensure_node(OTHER).await;
    db::set_nats_key(OTHER, &other_key.public_key())
        .await
        .unwrap();
    test_legacy(OTHER, None).await;
    for node in [NODE, OTHER] {
        db::sql("UPDATE nodes SET seal_key = ?2 WHERE name = ?1")
            .unwrap()
            .bind(node)
            .bind(seal.public())
            .statement()
            .await
            .unwrap();
    }
    let agent = async |client: &Client, token: &str| {
        state.bus.ensure_node(token).await.unwrap();
        let lists = Lists::default();
        let (client, token) = (client.clone(), token.to_owned());
        laravel::task::spawn(takes_logs(client, token, seal.clone(), lists.clone()));
        lists
    };
    let former = rig.as_name().await.unwrap();
    let other = async_nats::ConnectOptions::with_nkey(other_key.seed().unwrap())
        .custom_inbox_prefix(subject::inbox(OTHER))
        .name(client(OTHER))
        .connect(&rig.live.url)
        .await
        .unwrap();
    let (applied, others) = (agent(&former, NODE).await, agent(&other, OTHER).await);
    let open = async |node: &'static str| {
        let log = crate::logs::follow(state, node, json!({}), 5, Vec::new(), "logs_failed").await;
        log.unwrap().into_body().into_data_stream()
    };
    let lines = |frame: Option<serde_json::Value>| frame.unwrap()["data"]["lines"].take();

    let (mut log, mut stays) = (open(NODE).await, open(OTHER).await);
    let stream = applied.lock().unwrap()[0][0].clone();
    let other_stream = others.lock().unwrap()[0][0].clone();
    publishes(&former, NODE, &stream, "one").await;
    publishes(&other, OTHER, &other_stream, "one").await;
    assert_eq!(lines(next_frame(&mut log).await), json!(["one"]));
    assert_eq!(lines(next_frame(&mut stays).await), json!(["one"]));

    // The log is no work that keeps the agent. While that only knows its identity, the log goes on.
    let learned = async || rig.ask(&former).await.is_ok();
    eventually("the agent learns its identity", learned).await;
    publishes(&former, NODE, &stream, "two").await;
    assert_eq!(lines(next_frame(&mut log).await), json!(["two"]));
    let mut waits = Box::pin(open(NODE));
    tokio::select! {
        _ = &mut waits => panic!("no log opens while the agent moves"),
        () = tokio::time::sleep(Duration::from_millis(100)) => {}
    }
    drop(waits);

    let moved = rig.as_identity().await.unwrap();
    assert_eq!(rig.wire().await, MOVED);
    assert_eq!(
        next_frame(&mut log).await.unwrap(),
        json!({"event": "log.ended", "data": {"stream": stream, "reason": "source_unavailable"}})
    );
    assert_eq!(next_frame(&mut log).await, None);
    assert!(state.log_streams.list(NODE).is_empty(), "no viewer is left");

    let now = agent(&moved, &id).await;
    let mut next = open(NODE).await;
    let next_stream = now.lock().unwrap()[0][0].clone();
    publishes(&moved, &id, &next_stream, "three").await;
    assert_eq!(lines(next_frame(&mut next).await), json!(["three"]));
    // One that was about to renew the old log when the node moved.
    let stale = json!({"streams": [{"id": stream}]});
    let stale =
        operations::send_action_over_nats(state, NODE, NODE, action::LOG_STREAMS_APPLY, stale);
    assert_eq!(stale.await.unwrap_err().code(), MOVING);
    let (until, renewed) = (applied.lock().unwrap().len(), others.lock().unwrap().len());
    tokio::time::sleep(crate::logs::RENEW * 3).await;
    assert_eq!(applied.lock().unwrap().len(), until);
    assert_eq!(state.bus.unfinished_orders(NODE).await.unwrap(), (0, 0));
    let lists = now.lock().unwrap().clone();
    assert!(lists.len() > 1, "the new log is renewed");
    assert!(lists.iter().all(|list| *list == [next_stream.as_str()]));
    assert!(others.lock().unwrap().len() > renewed);
    publishes(&other, OTHER, &other_stream, "two").await;
    assert_eq!(lines(next_frame(&mut stays).await), json!(["two"]));
}
