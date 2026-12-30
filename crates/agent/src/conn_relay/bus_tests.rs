//! The relay over a real message bus, with a stand-in for Conn Server at one end and for the Hub at the other.

use std::sync::Mutex;

use axum::http::StatusCode;
use orbit_bus::Bus;
use orbit_bus_client::client::{Request, Serving};
use orbit_bus_client::proto::Refusal;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::bytes::Bytes;
use tokio_util::task::AbortOnDropHandle;

use super::tests::fake_conn::{self, Collect, Conn, Guest, ended, frame, settled, synchronized};
use super::*;
use crate::test_bus::{Fleet, NODE, SOON, eventually, logs};

type Stream = UnboundedSender<String>;

/// What the Hub answers with, and what it was told.
#[derive(Default)]
struct Desk {
    instances: Mutex<Vec<u64>>,
    /// Each observation it took, as it came.
    told: Mutex<Vec<Bytes>>,
    /// How often it refuses each event before it takes it, and with which code.
    refuses: Mutex<HashMap<String, (usize, &'static str)>>,
    refused: Mutex<Vec<String>>,
}

fn read(body: &Bytes) -> Observation {
    serde_json::from_slice(body).unwrap()
}

impl Desk {
    fn answer(&self, request: &Request) -> Result<Bytes, Refusal> {
        if request.subject == fleet::to_hub(ask::CONN_INVENTORY, NODE) {
            let instances = self.instances.lock().unwrap().clone();
            return Ok(serde_json::to_vec(&Inventory { instances }).unwrap().into());
        }
        assert_eq!(request.subject, fleet::to_hub(ask::CHAT, NODE));
        let id = read(&request.payload).event_id;
        if let Some((left, code)) = self.refuses.lock().unwrap().get_mut(&id)
            && *left > 0
        {
            *left -= 1;
            self.refused.lock().unwrap().push(id);
            return Err(Refusal::new(code, "not now"));
        }
        self.told.lock().unwrap().push(request.payload.clone());
        Ok("null".into())
    }

    /// The events told so far, by their IDs.
    fn ids(&self) -> Vec<String> {
        let told = self.told.lock().unwrap();
        told.iter().map(|body| read(body).event_id).collect()
    }

    /// Waits until exactly the events `ids` were told, each chat's in this order, and forgets them.
    async fn hears(&self, ids: &[&str]) {
        let what = format!("the Hub hears {ids:?}");
        let heard = tokio::time::timeout(SOON, async {
            while self.ids().len() < ids.len() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(heard.await.is_ok(), "{what}: {:?}", self.ids());
        assert_eq!(self.ids(), ids, "{what}");
        self.told.lock().unwrap().clear();
    }
}

/// A run of the Hub. Dropped, the Hub is away.
struct Hub {
    client: Client,
    _serving: Serving,
}

struct World {
    fleet: Arc<Fleet>,
    bus: Bus,
    desk: Arc<Desk>,
    conn: Conn,
    node: Client,
    _relay: AbortOnDropHandle<()>,
}

async fn hub(fleet: &Fleet, bus: &Bus, desk: &Arc<Desk>) -> Hub {
    let client = fleet.hub(bus).await;
    let desk = Arc::clone(desk);
    let serving = client.serve_calls("hub.*.*", move |request| {
        let answer = desk.answer(&request);
        async move { answer }
    });
    let serving = serving.await.unwrap();
    Hub {
        client,
        _serving: serving,
    }
}

fn relay(origin: &str) -> Relay<Guest> {
    let guest = Guest {
        origin: origin.to_owned(),
        ..Guest::default()
    };
    Relay {
        gone_after: Duration::ZERO,
        bus_pause: Duration::from_millis(20),
        ..Relay::new(guest, "/srv/workspace").unwrap()
    }
}

/// A node that follows Instance 7, and the Hub it tells.
async fn world() -> (World, Hub) {
    let fleet = Fleet::new();
    let bus = fleet.any_bus("one").await;
    let desk = Arc::new(Desk::default());
    desk.instances.lock().unwrap().push(7);
    let hub = hub(&fleet, &bus, &desk).await;
    let conn = fake_conn::start().await;
    let node = fleet.node(&bus).await;
    let (follower, client) = (Arc::new(relay(&conn.origin)), node.clone());
    let follow = tokio::spawn(async move { follower.follow_bus(client, NODE).await.unwrap() });
    let world = World {
        fleet,
        bus,
        desk,
        conn,
        node,
        _relay: AbortOnDropHandle::new(follow),
    };
    (world, hub)
}

impl World {
    /// The relay's next connection to the Conn Server.
    async fn stream(&mut self) -> Stream {
        let stream = tokio::time::timeout(SOON, self.conn.streams.recv());
        stream.await.expect("in time").expect("open")
    }

    async fn hub(&self) -> Hub {
        hub(&self.fleet, &self.bus, &self.desk).await
    }

    /// Ends the run of the Hub, and waits until the node knows.
    async fn without(&self, hub: Hub) {
        hub.client.close().await;
        let presence = self.node.hub();
        eventually("the Hub is away", || {
            use orbit_bus_client::proto::control::HubPresence;
            *presence.borrow() == HubPresence::Offline
        })
        .await;
    }

    async fn settles(&mut self, thread: &str, run: &str) {
        let wait = tokio::time::timeout(SOON, self.conn.waits.recv());
        let wait = wait.await.expect("in time").expect("open");
        assert_eq!(wait.arguments["threadId"], thread);
        wait.reply.send(settled(run)).unwrap();
    }
}

fn turn(stream: &Stream, thread: &str, kind: &str, run: &str) {
    let id = format!("{thread}:{kind}:{run}");
    frame(stream, &id, kind, thread, json!({"runId": run}));
}

fn asks(stream: &Stream, thread: &str, request: &str) {
    let id = format!("{thread}:waiting_for_input:{request}");
    let extra = json!({"kind": "input", "runId": format!("run:{thread}:1"), "requestId": request});
    frame(stream, &id, "waiting_for_input", thread, extra);
}

fn resolved(stream: &Stream, thread: &str, request: &str) {
    let id = format!("{thread}:input_resolved:{request}");
    let extra = json!({"requestId": request});
    frame(stream, &id, "input_resolved", thread, extra);
}

/// The whole status goes to each run of the Hub and over each connection of the node, though Conn says nothing new.
#[tokio::test(flavor = "multi_thread")]
async fn the_full_status_is_told_on_connect_and_when_the_hub_is_back() {
    let (mut world, first) = world().await;
    let stream = world.stream().await;
    ended(&stream, "a", "run:a:1");
    asks(&stream, "b", "q1");
    turn(&stream, "c", "turn_started", "run:c:1");
    synchronized(&stream);
    let status = ["a:turn_finished:run:a:1", "b:waiting_for_input:q1"];
    world.desk.hears(&status).await;
    world.settles("a", "run:a:1").await;
    world.desk.hears(&["a:work_settled:run:a:1"]).await;

    let [end, question] = status;
    let status = [end, "a:work_settled:run:a:1", question];
    world.without(first).await;
    let _second = world.hub().await;
    world.desk.hears(&status).await;

    // The bus itself was away, and with it both ends.
    let address = world.bus.address;
    let mut before = world.node.status();
    let connection = before.borrow().connected.clone().unwrap().connection_id;
    let bus = world.fleet.bus("two", address);
    drop(std::mem::replace(
        &mut world.bus,
        world.fleet.any_bus("spare").await,
    ));
    world.bus = bus.await;
    // It lets nobody in before the Hub told it who may.
    let _third = world.hub().await;
    let again = before.wait_for(|status| {
        status
            .connected
            .as_ref()
            .is_some_and(|on| on.connection_id != connection)
    });
    tokio::time::timeout(SOON, again).await.unwrap().unwrap();
    eventually("the Hub is told of all again", || {
        world.desk.ids().ends_with(&status.map(str::to_owned))
    })
    .await;
    assert!(world.conn.streams.try_recv().is_err(), "the same stream");
}

/// Two turns end while the Hub is away, one question is answered, and another comes and goes. The Hub learns how it is now.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_that_ended_while_the_bus_was_away_ends_up_finished() {
    let (mut world, first) = world().await;
    let stream = world.stream().await;
    turn(&stream, "a", "turn_started", "run:a:1");
    asks(&stream, "a", "q1");
    synchronized(&stream);
    world.desk.hears(&["a:waiting_for_input:q1"]).await;

    world.without(first).await;
    resolved(&stream, "a", "q1");
    ended(&stream, "a", "run:a:1");
    turn(&stream, "a", "turn_started", "run:a:2");
    asks(&stream, "a", "q2");
    resolved(&stream, "a", "q2");
    ended(&stream, "a", "run:a:2");
    // Its work settles last, so all of it is known here then.
    world.settles("a", "run:a:2").await;
    let closed = &world.conn.calls.closed;
    eventually("the wait is answered", || closed.load(Ordering::SeqCst) > 0).await;
    let _second = world.hub().await;
    let now = [
        "a:input_resolved:q1",
        "a:turn_finished:run:a:2",
        "a:work_settled:run:a:2",
    ];
    world.desk.hears(&now).await;
}

/// The Conn Server stops with two chats at work. It stays away, and then it starts again with one of them cancelled and the
/// other unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_conn_server_leaves_no_chat_running() {
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    ended(&stream, "a", "run:a:1");
    turn(&stream, "b", "turn_started", "run:b:1");
    turn(&stream, "c", "turn_started", "run:c:1");
    synchronized(&stream);
    world.desk.hears(&["a:turn_finished:run:a:1"]).await;

    world.conn.stop().await;
    drop(stream);
    let gone = [
        "b:conn_server_stopped:run:b:1",
        "c:conn_server_stopped:run:c:1",
    ];
    let (told, desk) = (gone.len(), Arc::clone(&world.desk));
    eventually("both runs are over", || desk.ids().len() == told).await;
    for body in &*desk.told.lock().unwrap() {
        let run_id = format!("run:{}:1", read(body).thread_id);
        assert_eq!(read(body).event, Event::TurnStopped { run_id });
    }
    desk.hears(&gone).await;

    world.conn.restart().await;
    let stream = world.stream().await;
    ended(&stream, "a", "run:a:1");
    turn(&stream, "b", "turn_interrupted", "run:b:1");
    synchronized(&stream);
    desk.hears(&["b:turn_interrupted:run:b:1"]).await;
}

/// A restart that the relay sees only as a new stream: what Conn does not say goes on is over.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_conn_server_leaves_no_chat_running() {
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    for thread in ["b", "c", "d", "e"] {
        let run = format!("run:{thread}:1");
        turn(&stream, thread, "turn_started", &run);
    }
    synchronized(&stream);
    drop(stream);
    let stream = world.stream().await;
    turn(&stream, "b", "turn_interrupted", "run:b:1");
    turn(&stream, "c", "turn_started", "run:c:2");
    turn(&stream, "e", "turn_started", "run:e:1");
    synchronized(&stream);
    let over = [
        "b:turn_interrupted:run:b:1",
        "c:conn_server_stopped:run:c:1",
        "d:conn_server_stopped:run:d:1",
    ];
    world.desk.hears(&over).await;
    // A live stop is told too, and the last one goes on to its end.
    turn(&stream, "c", "turn_interrupted", "run:c:2");
    world.desk.hears(&["c:turn_interrupted:run:c:2"]).await;
    ended(&stream, "e", "run:e:1");
    world.desk.hears(&["e:turn_finished:run:e:1"]).await;
}

/// Both transports carry one status in the same words, by which the Hub counts it once. NATS carries no stopped run.
#[tokio::test(flavor = "multi_thread")]
async fn the_same_status_over_both_transports_is_the_same_to_the_hub() {
    let (mut world, _hub) = world().await;
    let (nats, mut stored) = tokio::sync::mpsc::unbounded_channel();
    let over_bus = world.stream().await;
    let origin = world.conn.origin.clone();
    let _nats = AbortOnDropHandle::new(tokio::spawn(async move {
        relay(&origin).relay_instance(7, &Collect(nats)).await;
    }));
    let over_nats = world.stream().await;
    for stream in [&over_bus, &over_nats] {
        turn(stream, "z", "turn_interrupted", "run:z:1");
        let failure = json!({"runId": "run:b:1", "errorClass": "provider_error",
            "errorCode": "overloaded", "errorReason": "server_error"});
        let id = "b:turn_failed:run:b:1";
        frame(stream, id, "turn_failed", "delegated-b", failure);
        ended(stream, "a", "run:a:1");
        asks(stream, "c", "q1");
        synchronized(stream);
    }
    for _ in 0..2 {
        world.settles("a", "run:a:1").await;
    }
    // What the Hub knows an observation by: all but where in a run of the agent it was seen.
    let identity = |observation: Observation| {
        let Observation {
            event_id, event, ..
        } = observation;
        let status = event.status(orbit_redact::plain_word);
        let event = serde_json::to_string(&status).unwrap();
        (
            observation.thread_id,
            observation.delegated,
            event_id,
            event,
        )
    };
    let mut on_nats = HashSet::new();
    while on_nats.len() < 4 {
        let next = tokio::time::timeout(SOON, stored.recv());
        on_nats.insert(identity(next.await.unwrap().unwrap()));
    }
    eventually("the bus has all", || world.desk.ids().len() == 5).await;
    let told = world.desk.told.lock().unwrap();
    let mut on_bus: HashSet<_> = told.iter().map(|body| identity(read(body))).collect();
    on_bus.retain(|(_, _, id, _)| id != "z:turn_interrupted:run:z:1");
    assert_eq!(on_nats, on_bus);
    assert!(stored.try_recv().is_err());
}

/// One that the Hub refuses is told again before anything later. One that it can never read holds up nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_status_is_told_again_before_what_follows() {
    let (mut world, _hub) = world().await;
    let [end, unreadable, question] = [
        "a:turn_finished:run:a:1",
        "b:turn_finished:run:b:1",
        "c:waiting_for_input:q1",
    ];
    world.desk.refuses.lock().unwrap().extend([
        (end.to_owned(), (3, "hub.failed")),
        (unreadable.to_owned(), (1, ask::INVALID)),
    ]);
    let stream = world.stream().await;
    ended(&stream, "a", "run:a:1");
    ended(&stream, "b", "run:b:1");
    asks(&stream, "c", "q1");
    synchronized(&stream);
    world.desk.hears(&[end, question]).await;
    let refused = world.desk.refused.lock().unwrap().clone();
    assert_eq!(refused, [end, end, end, unreadable]);
}

/// The Hub's notice brings a new Instance, and the relay lets go of one that is not named any more.
#[tokio::test(flavor = "multi_thread")]
async fn the_relay_follows_the_instances_the_hub_names() {
    let (mut world, hub) = world().await;
    let stream = world.stream().await;
    synchronized(&stream);
    let name = async |instances: &[u64]| {
        *world.desk.instances.lock().unwrap() = instances.to_vec();
        let subject = Notice::Instances.subject(NODE);
        hub.client.publish(&subject, Bytes::new()).await.unwrap();
    };
    name(&[7, 8]).await;
    let other = tokio::time::timeout(SOON, world.conn.streams.recv());
    let other = other.await.unwrap().unwrap();
    ended(&other, "a", "run:a:1");
    synchronized(&other);
    eventually("the new one is told of", || !world.desk.ids().is_empty()).await;
    assert_eq!(read(&world.desk.told.lock().unwrap()[0]).instance_id, 8);
    assert!(!stream.is_closed(), "the first one stays");
    name(&[8]).await;
    eventually("the first one is let go", || stream.is_closed()).await;
    assert!(!other.is_closed());
}

/// Conn Server puts text and credentials wherever it can. The Hub gets the status, and neither it nor a log gets the rest.
#[tokio::test]
async fn no_message_text_or_credential_leaves_the_node_or_reaches_a_log() {
    const TEXT: &str = "synthetic words of a person";
    const KEY: &str = "sk-ant-api03-SyntheticSyntheticSyntheticSynthetic";
    let (log, _guard) = logs();
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    let with = |mut extra: Value| {
        for field in ["text", "title", "lastError", "message"] {
            extra[field] = json!(format!("{TEXT} {KEY}"));
        }
        extra
    };
    let failure = json!({"runId": "run:a:1", "errorClass": TEXT, "errorCode": KEY});
    let failed = "a:turn_failed:run:a:1";
    frame(&stream, failed, "turn_failed", "a", with(failure));
    let started = with(json!({"runId": "run:b:1"}));
    frame(
        &stream,
        "b:turn_started:run:b:1",
        "turn_started",
        "b",
        started,
    );
    let question = with(json!({"kind": "input", "runId": "run:b:1", "requestId": "q1"}));
    let id = "b:waiting_for_input:q1";
    frame(&stream, id, "waiting_for_input", "b", question);
    synchronized(&stream);
    let wait = tokio::time::timeout(SOON, world.conn.waits.recv());
    // The session's own token is the fake's `observe-1`.
    let refusal = format!("no access with observe-1 or {KEY}");
    let refusal = json!({"isError": true, "content": [{"type": "text", "text": refusal}]});
    let wait = wait.await.unwrap().unwrap();
    wait.reply.send((StatusCode::OK, refusal)).unwrap();
    eventually("all is told", || world.desk.ids().len() == 3).await;
    world.conn.stop().await;
    drop(stream);
    eventually("the stop is told", || world.desk.ids().len() == 4).await;

    let told = world.desk.told.lock().unwrap().clone();
    let refused = told.iter().map(read).find_map(|it| match it.event {
        Event::WaitRefused { message, .. } => Some(message),
        _ => None,
    });
    assert_eq!(refused.as_deref(), Some(conn::WAIT_REFUSED));
    let log = log.lock().unwrap().clone();
    assert!(String::from_utf8_lossy(&log).contains("reconnecting Conn events"));
    for body in told.iter().map(|body| &body[..]).chain([&log[..]]) {
        let body = String::from_utf8_lossy(body);
        for secret in [TEXT, KEY, "observe-1"] {
            assert!(!body.contains(secret), "{secret} in {body:.2000}");
        }
    }
}
