//! The follower against a real QUIC server.

use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use orbit_bus_client::link::{self, Link, Receiver, Sender};
use orbit_bus_client::proto::control::{Auth, FromBus, Hello, Welcome};
use orbit_bus_client::proto::stream::{Answer, Open};
use orbit_bus_client::proto::{Frame, Id, Principal, Refusal};
use orbit_bus_client::tls::{self, Identity};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};
use serde_json::json;

use super::tests::EVERYTHING;
use super::*;
use crate::hub::{BoxFuture, HubError, HubMethod, HubResponse};

const SOON: Duration = Duration::from_secs(10);
const QUICK: Pace = Pace {
    retry: Duration::from_millis(200),
    refresh_early: Duration::from_millis(500),
};

/// A Fleet Root CA and the bus servers it signs.
struct Fleet {
    root: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Fleet {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        Self {
            root: params.self_signed(&key).unwrap().pem(),
            issuer: Issuer::new(params, key),
        }
    }

    fn bus(&self) -> Arc<BusServer> {
        let key = KeyPair::generate().unwrap();
        let name = Principal::Bus("test".into()).certificate_name().unwrap();
        let mut params = CertificateParams::new([name, "127.0.0.1".into()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        let identity = Identity::from_pem(&certificate.pem(), &key.serialize_pem()).unwrap();
        let tls = tls::server(&self.root, &identity).unwrap();
        let config = link::server(&tls, Tuning::default()).unwrap();
        let socket = quinn::Endpoint::server(config, (Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let server = Arc::new(BusServer {
            socket,
            orders: broadcast::channel(16).0,
            seen: Mutex::default(),
        });
        tokio::spawn(Arc::clone(&server).serve());
        server
    }
}

/// What a test makes the bus do to each connection.
#[derive(Clone)]
enum Order {
    Publish(Value),
    Missed,
    Hub(HubPresence),
    Close(&'static str),
}

#[derive(Default)]
struct Seen {
    /// Tickets that count no more.
    ended: HashSet<Vec<u8>>,
    /// Tickets of an identity the bus does not know.
    unknown: HashSet<Vec<u8>>,
    /// The ticket of each connection that was let in.
    joined: Vec<Vec<u8>>,
    /// The tickets that replaced one on a live connection.
    refreshed: Vec<Vec<u8>>,
}

/// The bus's side of the protocol for one subscription, on the same link and TLS as the real one. Conn may not depend on
/// `orbit-bus` itself (`contracts/check_boundaries.py`).
struct BusServer {
    socket: quinn::Endpoint,
    orders: broadcast::Sender<Order>,
    seen: Mutex<Seen>,
}

impl BusServer {
    fn endpoint(&self) -> String {
        format!("quic://{}", self.socket.local_addr().unwrap())
    }

    fn order(&self, order: Order) {
        assert!(self.orders.send(order).is_ok(), "nobody is connected");
    }

    async fn serve(self: Arc<Self>) {
        while let Some(incoming) = self.socket.accept().await {
            if let Ok(connection) = incoming.await {
                let link = Link::accepted(connection);
                tokio::spawn(Arc::clone(&self).connection(link));
            }
        }
    }

    async fn connection(self: Arc<Self>, link: Link) -> Result<(), Error> {
        let (mut control, mut hello) = link.accept().await?;
        let head = hello.recv::<Hello>().await?.expect("a hello").head;
        let Auth::Ticket(ticket) = head.auth else {
            panic!("an app has a ticket");
        };
        let ended = self.seen.lock().unwrap().ended.contains(&ticket);
        if ended {
            link.close(&Refusal::new(code::TICKET_EXPIRED, "the ticket is over"));
            return Ok(());
        }
        if self.seen.lock().unwrap().unknown.contains(&ticket) {
            link.close(&Refusal::new(code::UNKNOWN_PRINCIPAL, "who is that"));
            return Ok(());
        }
        let mut orders = self.orders.subscribe();
        let welcome = FromBus::Welcome(Welcome {
            bus_id: "test".into(),
            connection_id: Id([1; 16]),
            session_id: head.session_id,
            principal: Principal::ConnUser("phone".into()),
            hub: online(1),
        });
        control.send(Frame::from(welcome)).await?;
        self.seen.lock().unwrap().joined.push(ticket);
        let mut subscription: Option<(Sender, Receiver)> = None;
        loop {
            tokio::select! {
                stream = link.accept() => {
                    let (mut sender, mut receiver) = stream?;
                    let frame = receiver.recv::<Open>().await?.expect("a request");
                    match frame.head {
                        Open::Subscribe { pattern } => {
                            assert_eq!(pattern, "conn.events");
                            sender.send(Frame::from(Answer::Opened)).await?;
                            subscription = Some((sender, receiver));
                        }
                        Open::RefreshTicket => {
                            self.seen.lock().unwrap().refreshed.push(frame.payload.to_vec());
                            sender.send(Frame::from(Answer::Done)).await?;
                            sender.finish();
                        }
                        other => panic!("an app does not ask for {other:?}"),
                    }
                }
                Ok(order) = orders.recv() => {
                    let subscriber = subscription.as_mut().map(|(sender, _)| sender);
                    match order {
                        Order::Publish(notice) => {
                            let head = Answer::Message {
                                subject: "conn.events".into(),
                                from: Principal::Hub,
                            };
                            let frame = Frame::new(head, notice.to_string().into());
                            subscriber.expect("a subscription").send(frame).await?;
                        }
                        Order::Missed => {
                            let frame = Frame::from(Answer::Missed { messages: 3 });
                            subscriber.expect("a subscription").send(frame).await?;
                        }
                        Order::Hub(hub) => control.send(Frame::from(FromBus::Hub(hub))).await?,
                        Order::Close(code) => {
                            link.close(&Refusal::new(code, "a test ends it"));
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

const fn online(session: u8) -> HubPresence {
    HubPresence::Online {
        hub_session_id: Id([session; 16]),
    }
}

/// The Hub's two realtime routes. Its tickets are `ticket-1`, `ticket-2` and so on.
struct Hub {
    bus: Mutex<Value>,
    lifetime: Duration,
    tickets: Mutex<u32>,
    /// It is on the bus, but does not answer yet.
    starting: AtomicBool,
    /// The app has no access any more.
    denies: AtomicBool,
    asked: AtomicU32,
}

impl Hub {
    fn new(bus: Value, lifetime: Duration) -> Arc<Self> {
        Arc::new(Self {
            bus: Mutex::new(bus),
            lifetime,
            tickets: Mutex::new(0),
            starting: AtomicBool::new(false),
            denies: AtomicBool::new(false),
            asked: AtomicU32::new(0),
        })
    }
}

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        assert!(request.root && request.body.is_none());
        self.asked.fetch_add(1, Ordering::SeqCst);
        let status = match (&self.starting, &self.denies) {
            (starting, _) if starting.load(Ordering::SeqCst) => 503,
            (_, denies) if denies.load(Ordering::SeqCst) => 403,
            _ => 200,
        };
        if status != 200 {
            return Box::pin(async move {
                let body = String::new();
                Ok(HubResponse { status, body })
            });
        }
        let data = match (request.method, request.path.as_str()) {
            (HubMethod::Get, "/realtime") => self.bus.lock().unwrap().clone(),
            (HubMethod::Post, "/realtime/auth") => {
                let mut tickets = self.tickets.lock().unwrap();
                *tickets += 1;
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                json!({
                    "ticket": URL_SAFE_NO_PAD.encode(format!("ticket-{tickets}")),
                    "expires_at": (now + self.lifetime).as_secs(),
                })
            }
            other => panic!("unexpected call {other:?}"),
        };
        Box::pin(async move {
            Ok(HubResponse {
                status: 200,
                body: json!({ "data": data }).to_string(),
            })
        })
    }
}

fn config(fleet: &Fleet, bus: &BusServer) -> Value {
    json!({
        "endpoints": [bus.endpoint()],
        "root": fleet.root,
        "subject": "conn.events",
        "auth_endpoint": "/api/v1/realtime/auth",
        "events": [],
    })
}

/// An app that follows `hub`, and everything it is told.
struct App {
    follower: TasksFollower,
    events: broadcast::Receiver<OrbitRealtimeEvent>,
    tasks: broadcast::Receiver<TasksInvalidation>,
}

impl App {
    fn start(hub: Arc<Hub>) -> Self {
        let client = OrbitTasksClient::new(hub);
        let tasks = client.subscribe();
        let follower = follow_at(&tokio::runtime::Handle::current(), client, QUICK);
        Self {
            events: follower.subscribe_events(),
            tasks,
            follower,
        }
    }

    async fn becomes(&self, expected: TasksLiveStatus) {
        let mut status = self.follower.status();
        let reached = timeout(SOON, status.wait_for(|status| *status == expected)).await;
        assert!(
            matches!(reached, Ok(Ok(_))),
            "the app never was {expected:?}"
        );
    }

    async fn event(&mut self) -> OrbitRealtimeEvent {
        timeout(SOON, self.events.recv()).await.unwrap().unwrap()
    }

    async fn reads_everything(&mut self) {
        let task = timeout(SOON, self.tasks.recv()).await.unwrap().unwrap();
        assert_eq!(task, TasksInvalidation::List);
        for expected in EVERYTHING {
            assert_eq!(self.event().await, expected);
        }
    }

    /// Nothing comes for longer than a batch takes.
    async fn stays_quiet(&mut self) {
        sleep(BATCH * 2).await;
        assert!(self.events.try_recv().is_err() && self.tasks.try_recv().is_err());
    }
}

const LONG: Duration = Duration::from_secs(900);

#[tokio::test]
async fn a_notice_reads_one_thing_again_and_a_gap_everything() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let mut app = App::start(Hub::new(config(&fleet, &bus), LONG));
    app.becomes(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    app.stays_quiet().await;

    bus.order(Order::Publish(
        json!({"type": "task.updated", "id": 7, "task_id": 7}),
    ));
    let task = timeout(SOON, app.tasks.recv()).await.unwrap().unwrap();
    assert_eq!(task, TasksInvalidation::Task(7));
    bus.order(Order::Publish(
        json!({"type": "conn.profile.updated", "id": null}),
    ));
    assert_eq!(app.event().await, OrbitRealtimeEvent::ProfileChanged);
    app.stays_quiet().await;

    bus.order(Order::Missed);
    app.reads_everything().await;

    // The Hub goes and comes back, and then restarts so fast that nobody sees it go.
    bus.order(Order::Hub(HubPresence::Offline));
    app.stays_quiet().await;
    for session in [1, 2] {
        bus.order(Order::Hub(online(session)));
        app.reads_everything().await;
    }

    let mut status = app.follower.status();
    status.mark_unchanged();
    bus.order(Order::Close(code::SHUTDOWN));
    timeout(SOON, status.changed()).await.unwrap().unwrap();
    app.becomes(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let joined = bus.seen.lock().unwrap().joined.clone();
    assert_eq!(joined, [b"ticket-1", b"ticket-1"], "one ticket was enough");
}

/// A Hub that restarts is on the bus before it answers. The app asks for everything only when it can get it.
#[tokio::test]
async fn a_gap_waits_until_the_hub_answers() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let hub = Hub::new(config(&fleet, &bus), LONG);
    let mut app = App::start(Arc::clone(&hub));
    app.reads_everything().await;

    hub.starting.store(true, Ordering::SeqCst);
    bus.order(Order::Hub(online(2)));
    app.stays_quiet().await;
    hub.starting.store(false, Ordering::SeqCst);
    app.reads_everything().await;
    app.stays_quiet().await;
}

/// An app without access leaves the bus and asks no more, wherever it hears of it: at the start, in a gap, or when the bus
/// cuts it off. It comes back once somebody refreshes its access.
#[tokio::test]
async fn an_app_without_access_asks_no_more_until_it_is_refreshed() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let hub = Hub::new(config(&fleet, &bus), LONG);
    hub.denies.store(true, Ordering::SeqCst);
    let mut app = App::start(Arc::clone(&hub));
    let revoked = Order::Close(code::REVOKED);
    for lost in [None, Some(Order::Hub(online(2))), Some(revoked)] {
        if let Some(lost) = lost {
            hub.denies.store(true, Ordering::SeqCst);
            bus.order(lost);
        }
        app.becomes(TasksLiveStatus::Polling).await;
        // What was asked before the refusal came may still be on its way.
        sleep(QUICK.retry * 2).await;
        let asked = hub.asked.load(Ordering::SeqCst);
        sleep(QUICK.retry * 8).await;
        assert_eq!(hub.asked.load(Ordering::SeqCst), asked);
        assert_eq!(*app.follower.status().borrow(), TasksLiveStatus::Polling);

        hub.denies.store(false, Ordering::SeqCst);
        app.follower.reconnect();
        app.becomes(TasksLiveStatus::Live).await;
        app.reads_everything().await;
    }
}

/// The machine got another identity: the bus knows the app's ticket no more, and the Hub gives it the next one.
#[tokio::test]
async fn a_ticket_of_a_former_identity_is_replaced() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let mut app = App::start(Hub::new(config(&fleet, &bus), LONG));
    app.reads_everything().await;
    let former = b"ticket-1".to_vec();
    bus.seen.lock().unwrap().unknown.insert(former);
    bus.order(Order::Close(code::REVOKED));
    app.reads_everything().await;
    let joined = bus.seen.lock().unwrap().joined.clone();
    assert_eq!(joined, [b"ticket-1", b"ticket-2"]);
}

#[tokio::test]
async fn a_ticket_is_replaced_on_the_live_connection() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let app = App::start(Hub::new(config(&fleet, &bus), Duration::from_secs(2)));
    app.becomes(TasksLiveStatus::Live).await;
    let refreshed = async {
        while bus.seen.lock().unwrap().refreshed.is_empty() {
            sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(SOON, refreshed).await.unwrap();
    let seen = bus.seen.lock().unwrap();
    assert_eq!(seen.refreshed[0], b"ticket-2");
    assert_eq!(seen.joined, [b"ticket-1"], "the connection stayed");
}

#[tokio::test]
async fn an_expired_ticket_is_replaced() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let mut app = App::start(Hub::new(config(&fleet, &bus), LONG));
    app.becomes(TasksLiveStatus::Live).await;
    app.reads_everything().await;

    bus.seen.lock().unwrap().ended.insert(b"ticket-1".to_vec());
    bus.order(Order::Close(code::TICKET_EXPIRED));
    app.reads_everything().await;
    app.becomes(TasksLiveStatus::Live).await;
    let joined = bus.seen.lock().unwrap().joined.clone();
    assert_eq!(joined, [b"ticket-1", b"ticket-2"]);
}

#[tokio::test]
async fn the_app_follows_the_bus_when_it_moves() {
    let fleet = Fleet::new();
    let (old, new) = (fleet.bus(), fleet.bus());
    let hub = Hub::new(config(&fleet, &old), LONG);
    let mut app = App::start(Arc::clone(&hub));
    app.becomes(TasksLiveStatus::Live).await;
    app.reads_everything().await;

    // The old bus still runs, but the Hub is on the new one.
    *hub.bus.lock().unwrap() = config(&fleet, &new);
    old.order(Order::Hub(HubPresence::Offline));
    app.reads_everything().await;
    assert_eq!(new.seen.lock().unwrap().joined, [b"ticket-2"]);
}

#[tokio::test]
async fn without_a_bus_the_app_polls_until_there_is_one() {
    let fleet = Fleet::new();
    let bus = fleet.bus();
    let mut none = config(&fleet, &bus);
    none["endpoints"] = json!([]);
    let hub = Hub::new(none, LONG);
    let mut app = App::start(Arc::clone(&hub));
    app.becomes(TasksLiveStatus::Polling).await;
    assert_eq!(*hub.tickets.lock().unwrap(), 0, "nothing needs a ticket");

    *hub.bus.lock().unwrap() = config(&fleet, &bus);
    app.becomes(TasksLiveStatus::Live).await;
    app.reads_everything().await;
}
