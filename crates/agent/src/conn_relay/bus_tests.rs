//! The relay over a real message bus, with a stand-in for Conn Server at one end and for the Hub at the other.

use std::sync::Mutex;

use axum::http::StatusCode;
use orbit_bus::Bus;
use orbit_bus_client::Client;
use orbit_bus_client::client::{Request, Serving};
use orbit_bus_client::proto::fleet::{self, Notice};
use orbit_bus_client::proto::{Refusal, control::HubPresence};
use orbit_proto::ask;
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

/// An observation in short: a statement as the chat's run, standing and open requests, and else the event's ID.
fn short(body: &Bytes) -> String {
    let observation = read(body);
    match observation.event {
        Event::Current {
            run_id,
            standing,
            requests,
        } => {
            let open: Vec<_> = requests.iter().map(|it| &*it.request_id).collect();
            format!("{run_id} {standing:?} {}", open.join(","))
                .trim_end()
                .to_owned()
        }
        _ => observation.event_id,
    }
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

    /// What was told so far, each [`short`].
    fn heard(&self) -> Vec<String> {
        self.told.lock().unwrap().iter().map(short).collect()
    }

    /// Waits until exactly `facts` were told, each [`short`] and in this order, and forgets them.
    async fn hears(&self, facts: &[&str]) {
        let heard = tokio::time::timeout(SOON, async {
            while self.heard().len() < facts.len() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(heard.await.is_ok(), "{facts:?}: {:?}", self.heard());
        assert_eq!(self.heard(), facts);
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
    agent: AbortOnDropHandle<()>,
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

/// The agent on `node`, which knows nothing from before.
fn agent(conn: &Conn, node: &Client) -> AbortOnDropHandle<()> {
    let (follower, client) = (Arc::new(relay(&conn.origin)), node.clone());
    AbortOnDropHandle::new(tokio::spawn(async move {
        follower.follow_bus(client, NODE).await.unwrap();
    }))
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
    let world = World {
        agent: agent(&conn, &node),
        fleet,
        bus,
        desk,
        conn,
        node,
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
    turn(&stream, "b", "turn_started", "run:b:1");
    asks(&stream, "b", "q1");
    turn(&stream, "c", "turn_started", "run:c:1");
    synchronized(&stream);
    let connect = [
        "a:turn_finished:run:a:1",
        "run:a:1 Ended",
        "b:waiting_for_input:q1",
        "run:b:1 Running q1",
        "run:c:1 Running",
    ];
    world.desk.hears(&connect).await;
    world.settles("a", "run:a:1").await;
    let settled = ["a:work_settled:run:a:1", "run:a:1 Settled"];
    world.desk.hears(&settled).await;

    let [end, _, question, asking, running] = connect;
    let whole = [end, settled[0], settled[1], question, asking, running];
    world.without(first).await;
    let second = world.hub().await;
    world.desk.hears(&whole).await;

    // The bus itself was away, and with it both ends.
    let address = world.bus.address;
    let mut before = world.node.status();
    let connection = before.borrow().connected.clone().unwrap().connection_id;
    let bus = world.fleet.bus("two", address);
    drop(std::mem::replace(
        &mut world.bus,
        world.fleet.any_bus("spare").await,
    ));
    second.client.close().await;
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
        world.desk.heard().ends_with(&whole.map(str::to_owned))
    })
    .await;
    assert!(world.conn.streams.try_recv().is_err(), "the same stream");
}

/// A run that begins is told as such, also in a chat that settled before and also when it began while the Hub was away.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_run_is_told_apart_from_the_settle_before_it() {
    let (mut world, first) = world().await;
    let stream = world.stream().await;
    synchronized(&stream);
    turn(&stream, "a", "turn_started", "run:a:1");
    world.desk.hears(&["run:a:1 Running"]).await;
    ended(&stream, "a", "run:a:1");
    let end = ["a:turn_finished:run:a:1", "run:a:1 Ended"];
    world.desk.hears(&end).await;
    world.settles("a", "run:a:1").await;
    let settled = ["a:work_settled:run:a:1", "run:a:1 Settled"];
    world.desk.hears(&settled).await;

    world.without(first).await;
    turn(&stream, "a", "turn_started", "run:a:2");
    // The end of another chat shows that the relay read so far.
    ended(&stream, "delegated-z", "z1");
    let _second = world.hub().await;
    eventually("all is told", || world.desk.heard().len() >= 5).await;
    let heard = world.desk.heard();
    assert_eq!(heard[..3], [end[0], settled[0], "run:a:2 Running"]);
}

/// Two turns end while the Hub is away, one question is answered, and another comes and goes. The Hub learns how it is now.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_that_ended_while_the_bus_was_away_ends_up_finished() {
    let (mut world, first) = world().await;
    let stream = world.stream().await;
    turn(&stream, "a", "turn_started", "run:a:1");
    asks(&stream, "a", "q1");
    synchronized(&stream);
    let asking = ["a:waiting_for_input:q1", "run:a:1 Running q1"];
    world.desk.hears(&asking).await;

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
        "a:turn_finished:run:a:2",
        "a:work_settled:run:a:2",
        "run:a:2 Settled",
    ];
    world.desk.hears(&now).await;
}

/// The agent starts anew while one question is answered and another stays open. It knows of neither from before, and still says
/// all that is open.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_that_starts_anew_tells_every_open_request_and_that_there_are_none() {
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    asks(&stream, "a", "q1");
    asks(&stream, "b", "q2");
    asks(&stream, "b", "q3");
    synchronized(&stream);
    eventually("the questions are told", || world.desk.heard().len() == 5).await;
    world.desk.told.lock().unwrap().clear();

    world.agent = agent(&world.conn, &world.node);
    let stream = world.stream().await;
    turn(&stream, "a", "turn_started", "run:a:1");
    turn(&stream, "b", "turn_started", "run:b:1");
    asks(&stream, "b", "q3");
    synchronized(&stream);
    let now = [
        "run:a:1 Running",
        "b:waiting_for_input:q3",
        "run:b:1 Running q3",
    ];
    world.desk.hears(&now).await;
}

/// The Conn Server stops with two chats at work and one whose work did not settle. It stays away, and then it starts again with
/// one cancelled, one going on after all and one unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_conn_server_leaves_no_chat_running() {
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    ended(&stream, "a", "run:a:1");
    turn(&stream, "b", "turn_started", "run:b:1");
    turn(&stream, "c", "turn_started", "run:c:1");
    synchronized(&stream);
    let work = [
        "a:turn_finished:run:a:1",
        "run:a:1 Ended",
        "run:b:1 Running",
        "run:c:1 Running",
    ];
    world.desk.hears(&work).await;

    world.conn.stop().await;
    drop(stream);
    let gone = [
        "run:a:1 Unreachable",
        "run:b:1 Unreachable",
        "run:c:1 Unreachable",
    ];
    world.desk.hears(&gone).await;

    world.conn.restart().await;
    let stream = world.stream().await;
    turn(&stream, "b", "turn_interrupted", "run:b:1");
    turn(&stream, "c", "turn_started", "run:c:1");
    synchronized(&stream);
    let back = ["run:a:1 Ended", "run:b:1 Stopped", "run:c:1 Running"];
    world.desk.hears(&back).await;
    // The first wait went with the server, and the chat it was for too.
    world.conn.waits.try_recv().unwrap();
    world.settles("b", "run:b:1").await;
    let settled = ["b:work_settled:run:b:1", "run:b:1 Settled"];
    world.desk.hears(&settled).await;
}

/// Something in front of the Conn Server still takes connections, and nobody answers: that is no Conn Server either.
#[tokio::test(flavor = "multi_thread")]
async fn a_port_that_answers_nothing_leaves_no_chat_running() {
    let (mut world, _hub) = world().await;
    let stream = world.stream().await;
    turn(&stream, "b", "turn_started", "run:b:1");
    synchronized(&stream);
    world.desk.hears(&["run:b:1 Running"]).await;
    world.conn.stop().await;
    let address = world
        .conn
        .origin
        .strip_prefix("http://")
        .unwrap()
        .to_owned();
    let door = tokio::net::TcpListener::bind(address).await.unwrap();
    let _door = AbortOnDropHandle::new(tokio::spawn(async move {
        while let Ok((caller, _)) = door.accept().await {
            drop(caller);
        }
    }));
    drop(stream);
    world.desk.hears(&["run:b:1 Unreachable"]).await;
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
    let running = ["b", "c", "d", "e"].map(|thread| format!("run:{thread}:1 Running"));
    let running: Vec<_> = running.iter().map(String::as_str).collect();
    world.desk.hears(&running).await;
    drop(stream);
    let stream = world.stream().await;
    turn(&stream, "b", "turn_interrupted", "run:b:1");
    turn(&stream, "c", "turn_started", "run:c:2");
    turn(&stream, "e", "turn_started", "run:e:1");
    synchronized(&stream);
    let now = ["run:b:1 Stopped", "run:c:2 Running", "run:d:1 Stopped"];
    world.desk.hears(&now).await;
    // A live stop is told too, and the last one goes on to its end.
    turn(&stream, "c", "turn_interrupted", "run:c:2");
    world.desk.hears(&["run:c:2 Stopped"]).await;
    ended(&stream, "e", "run:e:1");
    let end = ["e:turn_finished:run:e:1", "run:e:1 Ended"];
    world.desk.hears(&end).await;
}

/// What the Hub gets of an event: the identity it knows it by, and what its extensions are given of it, which is the thread,
/// whether it was delegated, the event's ID and the event. The identity alone proves nothing of the rest: it can be of the
/// whole event, from before the node left something out.
type Got = (String, String, bool, String, Value);

/// What the Hub must get over the bus of an event that went over NATS as `observation`.
fn expected(observation: &Observation) -> Got {
    let safe = observation.event.status(orbit_redact::plain_word);
    parts(observation.identity(), observation, &safe)
}

/// What the Hub got in `body`, just as it came.
fn got(body: &[u8]) -> Got {
    let chat: ask::Chat = serde_json::from_slice(body).unwrap();
    let observation = &chat.observation;
    parts(chat.identity(), observation, &observation.event)
}

fn parts(identity: String, observation: &Observation, event: &Event) -> Got {
    (
        identity,
        observation.thread_id.clone(),
        observation.delegated,
        observation.event_id.clone(),
        serde_json::to_value(event).unwrap(),
    )
}

/// Whether the Hub gets the same of each event over both transports, and knows each by an identity of its own. It gives its
/// extensions only the first of two that share one.
fn agree(on_nats: &[Got], on_bus: &[Got]) -> bool {
    let set = |all: &[Got]| all.iter().cloned().collect::<HashSet<_>>();
    let own = |all: &[Got]| all.iter().map(|it| &it.0).collect::<HashSet<_>>().len() == all.len();
    set(on_nats) == set(on_bus) && own(on_nats) && own(on_bus)
}

/// Both transports carry one event in the same words, by which the Hub counts it once. NATS carries no statement.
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
            "errorCode": "synthetic words", "errorReason": "server_error"});
        let id = "b:turn_failed:run:b:1";
        frame(stream, id, "turn_failed", "delegated-b", failure);
        ended(stream, "a", "run:a:1");
        asks(stream, "c", "q1");
        synchronized(stream);
    }
    let mut waits = Vec::new();
    while waits.len() < 3 {
        let wait = tokio::time::timeout(SOON, world.conn.waits.recv());
        let wait = wait.await.unwrap().unwrap();
        waits.push(wait.arguments["threadId"].as_str().unwrap().to_owned());
        let run = format!("run:{}:1", waits.last().unwrap());
        wait.reply.send(settled(&run)).unwrap();
    }
    waits.sort();
    assert_eq!(waits, ["a", "a", "z"], "NATS asks nothing about a stop");
    let mut on_nats = Vec::new();
    while on_nats.len() < 4 {
        let next = tokio::time::timeout(SOON, stored.recv());
        on_nats.push(next.await.unwrap().unwrap());
    }
    let events = || {
        let told = world.desk.told.lock().unwrap();
        let events = told.iter().filter(|body| {
            let Observation {
                event, thread_id, ..
            } = read(body);
            !matches!(event, Event::Current { .. }) && thread_id != "z"
        });
        events.cloned().collect::<Vec<_>>()
    };
    eventually("the bus has all", || events().len() == 4).await;
    let bodies = events();
    let mut want: Vec<_> = on_nats.iter().map(expected).collect();
    let mut have: Vec<_> = bodies.iter().map(|body| got(body)).collect();
    assert_eq!((want.len(), have.len()), (4, 4));
    assert!(agree(&want, &have), "{want:#?} {have:#?}");
    assert!(stored.try_recv().is_err());

    // Were the settle known by the identity of its run's end, the Hub would take it for told, though both transports agree.
    for side in [&mut want, &mut have] {
        let of = |kind: &str| side.iter().position(|it| it.4["type"] == kind).unwrap();
        let (end, settle) = (of("turn_finished"), of("work_settled"));
        side[settle].0 = side[end].0.clone();
    }
    assert!(!agree(&want, &have), "one identity for two events");

    // The failure lost its private code on the way, and its digest is of the whole. Whatever else was wrong in it would show.
    let failed = |it: &Observation| matches!(it.event, Event::TurnFailed { .. });
    let whole = on_nats.iter().find(|it| failed(it)).unwrap();
    let body = bodies.iter().find(|body| failed(&read(body))).unwrap();
    assert!(!String::from_utf8_lossy(body).contains("synthetic words"));
    let sent: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(sent["whole"], whole.identity());
    let changed = |field: &str, value: Value| {
        assert_ne!(sent[field], value, "{field}");
        let mut sent = sent.clone();
        sent[field] = value;
        got(&serde_json::to_vec(&sent).unwrap())
    };
    for (field, value) in [
        ("run_id", json!("run:b:2")),
        ("error_reason", json!("rate_limited")),
        ("error_reason", Value::Null),
        ("error_class", Value::Null),
        ("error_code", json!("synthetic words")),
        ("type", json!("turn_finished")),
        ("event_id", json!("b:turn_failed:run:b:2")),
        ("thread_id", json!("b")),
        ("delegated", json!(false)),
        ("whole", json!("0".repeat(64))),
    ] {
        assert_ne!(changed(field, value), expected(whole), "{field}");
    }
    assert_eq!(got(body), expected(whole));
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
    turn(&stream, "c", "turn_started", "run:c:1");
    asks(&stream, "c", "q1");
    synchronized(&stream);
    let heard = [
        end,
        "run:a:1 Ended",
        "run:b:1 Ended",
        question,
        "run:c:1 Running q1",
    ];
    world.desk.hears(&heard).await;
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
    eventually("the new one is told of", || !world.desk.heard().is_empty()).await;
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
    let heard = |fact: &str| world.desk.heard().iter().any(|it| it == fact);
    eventually("the refusal is told", || {
        heard("a:wait_refused:a:turn_failed:run:a:1") && heard("run:b:1 Running q1")
    })
    .await;
    world.conn.stop().await;
    drop(stream);
    eventually("the stop is told", || heard("run:b:1 Unreachable q1")).await;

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
