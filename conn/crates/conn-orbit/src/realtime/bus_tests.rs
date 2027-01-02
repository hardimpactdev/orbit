//! The follower on Orbit's message bus.
//!
//! `live_bus_*` run a real `orbit-bus` on loopback and need its binary in `ORBIT_TEST_BUS_SERVER`.
//! `conn/crates/conn-orbit/tests/live-bus.sh` builds it from this tree and runs them with every other
//! realtime test, as the task check does.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{SocketAddr, UdpSocket};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use ed25519_dalek::SigningKey;
use orbit_bus_client::client::Synced;
use orbit_bus_client::link::Tuning;
use orbit_bus_client::proto::directory::{Directory, Update};
use orbit_bus_client::proto::inspect::Report;
use orbit_bus_client::proto::ticket::Claims;
use orbit_bus_client::proto::{Id, Principal, fleet};
use orbit_bus_client::{Client, Config, Credentials};
use rcgen::{BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair};

use super::*;
use crate::hub::{BoxFuture, HubError, HubMethod, HubResponse};

const SOON: Duration = Duration::from_secs(20);
const USER: &str = "7";
/// Everything a full read asks for.
const ALL: [Heard; 5] = [
    Heard::Tasks(TasksInvalidation::List),
    Heard::App(OrbitRealtimeEvent::FleetChanged),
    Heard::App(OrbitRealtimeEvent::ProfileChanged),
    Heard::App(OrbitRealtimeEvent::PullRequestsInvalidated),
    Heard::App(OrbitRealtimeEvent::AnnotationsInvalidated),
];

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A case of the monorepo's `contracts/realtime-auth.json`.
fn contract(case: &str) -> (u16, Value) {
    let contract: Value =
        serde_json::from_str(include_str!("../../../../../contracts/realtime-auth.json")).unwrap();
    let status = contract[case]["status"].as_u64().unwrap();
    (
        u16::try_from(status).unwrap(),
        contract[case]["answer"].clone(),
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// All that this process logs. The bus's client logs through `tracing`, which goes here as well.
struct Log(Mutex<String>);

static LOG: Log = Log(Mutex::new(String::new()));

impl log::Log for Log {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        lock(&self.0).push_str(&format!("{} {}\n", record.target(), record.args()));
    }

    fn flush(&self) {}
}

fn capture_log() {
    static START: Once = Once::new();
    START.call_once(|| {
        log::set_logger(&LOG).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
}

type Answer = dyn Fn() -> (u16, Value) + Send + Sync;

/// A Hub whose two realtime answers a test sets. It counts how often each is asked for.
struct Hub {
    show: Mutex<Arc<Answer>>,
    auth: Mutex<Arc<Answer>>,
    shown: AtomicUsize,
    granted: AtomicUsize,
}

impl Hub {
    fn new(
        show: impl Fn() -> (u16, Value) + Send + Sync + 'static,
        auth: impl Fn() -> (u16, Value) + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            show: Mutex::new(Arc::new(show)),
            auth: Mutex::new(Arc::new(auth)),
            shown: AtomicUsize::new(0),
            granted: AtomicUsize::new(0),
        })
    }

    fn shows(&self, answer: impl Fn() -> (u16, Value) + Send + Sync + 'static) {
        *lock(&self.show) = Arc::new(answer);
    }

    fn grants(&self, answer: impl Fn() -> (u16, Value) + Send + Sync + 'static) {
        *lock(&self.auth) = Arc::new(answer);
    }

    fn asked(&self) -> (usize, usize) {
        (
            self.shown.load(Ordering::SeqCst),
            self.granted.load(Ordering::SeqCst),
        )
    }
}

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        assert!(request.root);
        let (answer, count) = match (request.method, request.path.as_str()) {
            (HubMethod::Get, "/realtime") => (&self.show, &self.shown),
            (HubMethod::Post, "/realtime/auth") => (&self.auth, &self.granted),
            other => panic!("unexpected call {other:?}"),
        };
        count.fetch_add(1, Ordering::SeqCst);
        let answer = Arc::clone(&*lock(answer));
        Box::pin(async move {
            let (status, body) = answer();
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heard {
    Tasks(TasksInvalidation),
    App(OrbitRealtimeEvent),
}

/// A follower and all that its consumers hear.
struct App {
    follower: TasksFollower,
    status: watch::Receiver<TasksLiveStatus>,
    tasks: broadcast::Receiver<TasksInvalidation>,
    events: broadcast::Receiver<OrbitRealtimeEvent>,
    refusals: Arc<Mutex<Vec<TasksErrorReason>>>,
}

/// Short pauses, and a poll that a second of silence proves absent.
fn quick() -> Timing {
    Timing {
        handshake: Duration::from_secs(2),
        retry: Duration::from_millis(50),
        longest_retry: Duration::from_millis(200),
        renew_early: Duration::from_secs(1),
        unoffered: Duration::from_secs(3),
        poll: Duration::from_millis(300),
    }
}

impl App {
    fn follow(hub: &Arc<Hub>, timing: Timing) -> Self {
        let transport: Arc<dyn HubTransport> = Arc::<Hub>::clone(hub);
        let client = OrbitTasksClient::new(transport);
        let tasks = client.subscribe();
        let refusals = Arc::new(Mutex::new(Vec::new()));
        let refused = Arc::clone(&refusals);
        let follower = follow(
            &tokio::runtime::Handle::current(),
            client,
            Box::new(move |reason| lock(&refused).push(reason)),
            timing,
        );
        Self {
            status: follower.status(),
            events: follower.subscribe_events(),
            follower,
            tasks,
            refusals,
        }
    }

    async fn heard(&mut self) -> Heard {
        let next = async {
            loop {
                // One that did not listen for long hears the newest.
                tokio::select! {
                    Ok(task) = self.tasks.recv() => return Heard::Tasks(task),
                    Ok(event) = self.events.recv() => return Heard::App(event),
                    else => {}
                }
            }
        };
        timeout(SOON, next).await.expect("nothing was heard")
    }

    /// Waits until every consumer was asked to read, whatever else comes meanwhile.
    async fn reads_everything(&mut self) {
        let mut left = ALL.to_vec();
        while !left.is_empty() {
            let heard = self.heard().await;
            left.retain(|other| *other != heard);
        }
        // A poll before it asked for some of it already. Only a full read asks for the fleet.
        let rest = self.drain(Duration::from_millis(100)).await;
        assert!(!rest.contains(&ALL[1]), "everything is read twice");
    }

    /// Waits for `wanted`, whatever else comes before it.
    async fn hears(&mut self, wanted: Heard) {
        while self.heard().await != wanted {}
    }

    async fn is(&mut self, wanted: TasksLiveStatus) {
        let reached = timeout(SOON, self.status.wait_for(|status| *status == wanted)).await;
        assert!(reached.is_ok(), "never {wanted:?}");
    }

    /// What is heard until nothing came for `pause`.
    async fn drain(&mut self, pause: Duration) -> Vec<Heard> {
        let mut all = Vec::new();
        loop {
            tokio::select! {
                Ok(task) = self.tasks.recv() => all.push(Heard::Tasks(task)),
                Ok(event) = self.events.recv() => all.push(Heard::App(event)),
                () = tokio::time::sleep(pause) => return all,
            }
        }
    }

    /// Nothing is heard for longer than a poll takes.
    async fn hears_nothing(&mut self) {
        let heard = self.drain(quick().poll * 3).await;
        assert_eq!(heard, [], "something was heard without a change");
    }
}

async fn eventually(what: &str, check: impl AsyncFn() -> bool) {
    let held = async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    assert!(timeout(SOON, held).await.is_ok(), "never happened: {what}");
}

/// The NATS address that a Hub may still name. It only tells whether someone came.
struct Nats {
    listener: std::net::TcpListener,
}

impl Nats {
    fn new() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        Self { listener }
    }

    fn url(&self) -> String {
        format!("wss://{}/", self.listener.local_addr().unwrap())
    }

    fn visited(&self) -> bool {
        self.listener.accept().is_ok()
    }
}

/// `answer` with the NATS at `nats`, and with `bus` in place of its own.
fn beside(mut answer: (u16, Value), nats: &Nats, bus: Value) -> (u16, Value) {
    answer.1["data"]["url"] = json!(nats.url());
    answer.1["data"]["bus"] = bus;
    answer
}

/// The contract's bus, at `address`.
fn bus_at(address: SocketAddr) -> Value {
    let mut bus = contract("bus_show").1["data"]["bus"].take();
    bus["endpoints"] = json!([format!("quic://{address}")]);
    bus
}

fn granted(case: &str) -> (u16, Value) {
    let mut answer = contract(case);
    answer.1["data"]["expires_at"] = json!(now() + 900);
    answer
}

// Without a bus server.

#[test]
fn an_offer_names_usable_endpoints_one_root_and_a_subject() {
    let good = contract("bus_show").1["data"]["bus"].take();
    assert!(bus::Offer::read(&good).is_ok());
    let root = good["root"].as_str().unwrap();
    for (field, bad) in [
        ("endpoints", Value::Null),
        ("endpoints", json!([])),
        ("endpoints", json!("quic://10.6.0.1:4470")),
        ("endpoints", json!([4470])),
        ("endpoints", json!(["wss://synthetic-private.test:4470"])),
        (
            "endpoints",
            json!(["quic://10.6.0.1:4470", "quic://synthetic-private@h:1"]),
        ),
        ("endpoints", json!(["quic://10.6.0.1:0"])),
        ("root", Value::Null),
        ("root", json!("")),
        ("root", json!("synthetic-private")),
        ("root", json!(format!("{root}{root}"))),
        (
            "root",
            json!("-----BEGIN CERTIFICATE-----\nc3ludGhldGlj\n-----END CERTIFICATE-----\n"),
        ),
        ("subject", Value::Null),
        ("subject", json!("")),
        ("subject", json!("conn.>")),
        ("subject", json!("synthetic-private event")),
    ] {
        let mut offered = good.clone();
        offered[field] = bad.clone();
        let refused = bus::Offer::read(&offered).expect_err(&bad.to_string());
        assert!(!refused.contains("synthetic-private"), "{refused}");
    }
    assert!(bus::Offer::read(&json!("quic://10.6.0.1:4470")).is_err());
}

/// The answers of a Hub that still names NATS and of one with the bus alone are followed alike.
#[tokio::test]
async fn mixed_and_bus_only_answers_give_the_offer_and_the_ticket() {
    for (show, grant) in [
        ("bus_show", "ticket_grant"),
        ("bus_only_show", "bus_only_grant"),
    ] {
        let hub = Hub::new(move || contract(show), move || contract(grant));
        let asked = ask(Arc::<Hub>::clone(&hub), None, Timing::default()).await;
        let Ok(Asked::Bus { offer, ticket, .. }) = asked else {
            panic!("{show} is not followed over the bus");
        };
        let expected = bus::Offer::read(&contract(show).1["data"]["bus"]).unwrap();
        assert_eq!(offer, expected, "{show}");
        assert_eq!(ticket, b"fixture-ticket", "{grant}");
    }
}

#[test]
fn a_ticket_is_renewed_before_it_ends_whatever_the_clock_says() {
    let early = Timing::default().renew_early;
    for (expires_at, expected) in [
        (now() + 900, GRANT_LIFETIME - early),
        (u64::MAX, GRANT_LIFETIME - early),
        (now() + 5, early),
        (0, early),
    ] {
        let grant: Grant = serde_json::from_value(json!({"expires_at": expires_at})).unwrap();
        let left = grant.renew_at(early) - Instant::now();
        assert!(left <= expected, "{expires_at}: {left:?}");
        assert!(
            left + Duration::from_secs(5) > expected,
            "{expires_at}: {left:?}"
        );
    }
}

/// Each notice asks for a read of what changed, and of nothing else.
#[test]
fn every_notice_asks_for_a_read_of_what_changed() {
    use OrbitRealtimeEvent::{
        AnnotationsInvalidated, FleetChanged, ProfileChanged, PullRequestsInvalidated,
    };
    let asks = |notice: Value| {
        let mut pending = Pending::default();
        serde_json::from_value::<bus::Notice>(notice)
            .unwrap()
            .apply(&mut pending);
        let events = [
            (pending.fleet_dirty, FleetChanged),
            (pending.profile_dirty, ProfileChanged),
            (pending.pull_requests_dirty, PullRequestsInvalidated),
            (pending.annotations_dirty, AnnotationsInvalidated),
        ];
        let events = events.into_iter().filter(|(dirty, _)| *dirty);
        let asked: Vec<Heard> = pending
            .batch
            .map(Heard::Tasks)
            .into_iter()
            .chain(events.map(|(_, event)| Heard::App(event)))
            .collect();
        assert_eq!(pending.batch_at.is_some(), !asked.is_empty());
        asked
    };
    let task = |id| [Heard::Tasks(TasksInvalidation::Task(id))];
    for kind in [
        "task.created",
        "task.updated",
        "task.deleted",
        "agent_thread.updated",
    ] {
        let notice = json!({"type": kind, "id": 9, "task_id": 4});
        assert_eq!(asks(notice), task(4), "{kind}");
    }
    for kind in [
        "task.created",
        "task.updated",
        "task.deleted",
        "task_group.created",
        "task_group.updated",
    ] {
        assert_eq!(asks(json!({"type": kind, "id": 9})), task(9), "{kind}");
    }
    // A task that only some may know can be any of them.
    for kind in [
        "tasks.updated",
        "task.updated",
        "agent_thread.updated",
        "task_group.updated",
    ] {
        let all = [Heard::Tasks(TasksInvalidation::List)];
        assert_eq!(asks(json!({"type": kind, "id": null})), all, "{kind}");
    }
    for (kind, event) in [
        ("node.created", Some(FleetChanged)),
        ("node.updated", Some(FleetChanged)),
        ("node.deleted", Some(FleetChanged)),
        ("instance.created", Some(FleetChanged)),
        ("instance.updated", Some(FleetChanged)),
        ("instance.deleted", Some(FleetChanged)),
        ("deployment.finished", Some(FleetChanged)),
        ("conn.environment.updated", Some(FleetChanged)),
        ("conn.profile.updated", Some(ProfileChanged)),
        ("pull_request.invalidated", Some(PullRequestsInvalidated)),
        ("annotation.invalidated", Some(AnnotationsInvalidated)),
        ("route.updated", None),
        ("activity.created", None),
    ] {
        let expected: Vec<Heard> = event.map(Heard::App).into_iter().collect();
        assert_eq!(asks(json!({"type": kind, "id": null})), expected, "{kind}");
    }
}

/// The clock stands still but for the follower's own waits, so an hour of silence takes no time.
#[tokio::test(start_paused = true)]
async fn a_refused_device_asks_again_only_after_its_access_was_refreshed() {
    for (case, reason) in [
        ("identity_unknown", TasksErrorReason::NotANode),
        ("access_required", TasksErrorReason::AccessRequired),
    ] {
        for (status, at_grant) in [(403, false), (403, true), (401, false), (401, true)] {
            let refusal = move || (status, contract(case).1);
            let hub = Hub::new(|| contract("bus_show"), || contract("ticket_grant"));
            let before = if at_grant {
                hub.grants(refusal);
                (1, 1)
            } else {
                hub.shows(refusal);
                (1, 0)
            };
            let mut app = App::follow(&hub, Timing::default());
            eventually("the refusal", async || !lock(&app.refusals).is_empty()).await;
            let hour = Duration::from_secs(3600);
            assert_eq!(app.drain(hour).await, [], "a poll has others ask the Hub");
            assert_eq!(hub.asked(), before, "{case} {status}");
            assert_eq!(*lock(&app.refusals), [reason]);
            assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);

            // Still refused: once more, however often the app says so.
            app.follower.retry_after_access_refresh();
            app.follower.retry_after_access_refresh();
            assert_eq!(app.drain(hour).await, []);
            assert_eq!(hub.asked(), (before.0 * 2, before.1 * 2));
            assert_eq!(*lock(&app.refusals), [reason, reason]);
            let mut admitted = app.follower.admitted();
            assert_eq!(*admitted.borrow(), 0, "it never admitted this device");

            // Its access is back: the Hub says so once it granted what was asked.
            hub.shows(|| contract("bus_show"));
            hub.grants(|| contract("ticket_grant"));
            app.follower.retry_after_access_refresh();
            timeout(SOON, admitted.changed())
                .await
                .expect("admitted")
                .unwrap();
            assert_eq!(*lock(&app.refusals), [reason, reason]);
        }
    }
}

/// Another request may meet the refusal first, while the follower still waits for the Hub or cannot reach it.
#[tokio::test(start_paused = true)]
async fn a_refusal_met_elsewhere_counts_until_the_next_attempt() {
    let hour = Duration::from_secs(3600);
    for away in [true, false] {
        let hub = Hub::new(
            move || {
                if away {
                    (503, json!({}))
                } else {
                    contract("bus_show")
                }
            },
            || contract("ticket_grant"),
        );
        let mut app = App::follow(&hub, Timing::default());
        app.drain(Duration::from_secs(1)).await;
        let attempt = app.follower.attempt();
        app.follower.refused(attempt, TasksErrorReason::NotANode);
        eventually("the refusal", async || !lock(&app.refusals).is_empty()).await;
        // Told again, as by a second request.
        app.follower.refused(attempt, TasksErrorReason::NotANode);
        let asked = hub.asked();
        assert_eq!(app.drain(hour).await, [], "a poll has others ask the Hub");
        assert_eq!(hub.asked(), asked);
        assert_eq!(*lock(&app.refusals), [TasksErrorReason::NotANode]);
        assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);

        app.follower.retry_after_access_refresh();
        // The answer to a request from before says nothing of this attempt.
        app.follower.refused(attempt, TasksErrorReason::NotANode);
        tokio::time::sleep(hour).await;
        assert!(hub.asked().0 > asked.0 + 1, "the follower goes on");
        assert_eq!(lock(&app.refusals).len(), 1);

        // One that it met itself is not reported again, nor kept for the next attempt.
        hub.shows(|| contract("access_required"));
        eventually("its own refusal", async || lock(&app.refusals).len() == 2).await;
        let attempt = app.follower.attempt();
        app.follower
            .refused(attempt, TasksErrorReason::AccessRequired);
        tokio::time::sleep(hour).await;
        assert_eq!(lock(&app.refusals).len(), 2);
        hub.shows(|| (503, json!({})));
        let asked = hub.asked();
        app.follower.retry_after_access_refresh();
        tokio::time::sleep(hour).await;
        assert!(hub.asked().0 > asked.0 + 1, "the follower goes on");
        assert_eq!(lock(&app.refusals).len(), 2);
    }
}

/// A Hub that is away, or fails the grant, says nothing of this device's access. One that has nothing to follow it with
/// admits it all the same.
#[tokio::test(start_paused = true)]
async fn only_a_hub_that_answers_admits_the_device() {
    let failed = || (503, json!({"error": {"code": "unavailable"}}));
    let nothing = || {
        (
            200,
            json!({"data": {"auth_endpoint": "/api/v1/realtime/auth"}}),
        )
    };
    let hub = Hub::new(failed, || contract("ticket_grant"));
    let app = App::follow(&hub, quick());
    let mut admitted = app.follower.admitted();
    eventually("a later request", async || hub.asked().0 >= 3).await;
    hub.shows(|| contract("bus_show"));
    hub.grants(failed);
    eventually("a later grant", async || hub.asked().1 >= 3).await;
    assert_eq!(*admitted.borrow_and_update(), 0);
    hub.shows(nothing);
    timeout(SOON, admitted.changed())
        .await
        .expect("admitted")
        .unwrap();
}

/// Another 403 is no refusal of the device, such as one that names a proxy or a profile.
#[tokio::test(start_paused = true)]
async fn another_refusal_is_asked_again() {
    let refusal = || {
        (
            403,
            json!({"error": {"code": "realtime.profile_forbidden"}}),
        )
    };
    let hub = Hub::new(|| contract("bus_show"), refusal);
    let app = App::follow(&hub, Timing::default());
    eventually("a later request", async || hub.asked().1 >= 3).await;
    assert!(lock(&app.refusals).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_offered_bus_without_a_ticket_or_with_a_bad_offer_is_asked_for_again_and_never_nats() {
    let nats = Arc::new(Nats::new());
    let bus = || contract("bus_show").1["data"]["bus"].take();
    let with = |field: &str, value: Value| {
        let mut bus = bus();
        bus[field] = value;
        bus
    };
    let without = |ticket: Value| {
        let mut answer = contract("ticket_grant");
        answer.1["data"]["ticket"] = ticket;
        answer
    };
    for (offered, grant) in [
        (bus(), contract("grant")),
        (bus(), without(Value::Null)),
        (bus(), without(json!(""))),
        (bus(), without(json!("not base64!"))),
        (bus(), without(json!("QUJD".repeat(400)))),
        (
            with("endpoints", json!(["quic://nowhere"])),
            contract("ticket_grant"),
        ),
        (with("root", json!("no PEM")), contract("ticket_grant")),
        (json!({}), contract("ticket_grant")),
        (json!(false), contract("ticket_grant")),
    ] {
        let at = Arc::clone(&nats);
        let show = beside(contract("bus_show"), &at, offered.clone());
        let hub = Hub::new(move || show.clone(), move || grant.clone());
        let mut app = App::follow(&hub, Timing::default());
        let began = Instant::now();
        eventually("three attempts", async || hub.asked().0 >= 3).await;
        assert!(began.elapsed() >= RETRY * 3, "no backoff: {offered}");
        app.is(TasksLiveStatus::Polling).await;
        assert!(!nats.visited(), "{offered} led to NATS");
    }
}

/// Whatever a Hub still says of NATS, one without a bus is polled and asked again, until it offers one.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_without_a_bus_is_polled_and_asked_until_it_offers_one() {
    // A bus that takes what is sent and never answers.
    let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = silent.local_addr().unwrap();
    let nats = Arc::new(Nats::new());
    for absent in [false, true] {
        let at = Arc::clone(&nats);
        let hub = Hub::new(
            move || {
                let mut answer = beside(contract("bus_show"), &at, Value::Null);
                if absent {
                    answer.1["data"].as_object_mut().unwrap().remove("bus");
                }
                answer
            },
            || granted("ticket_grant"),
        );
        let mut app = App::follow(&hub, quick());
        app.is(TasksLiveStatus::Polling).await;
        // Nobody tells of a change, so the poll has it read, again and again.
        for _ in 0..2 {
            app.hears(Heard::Tasks(TasksInvalidation::List)).await;
            app.hears(Heard::App(OrbitRealtimeEvent::ProfileChanged))
                .await;
        }
        eventually("the Hub is asked again", async || hub.asked().0 >= 3).await;
        assert_eq!(hub.asked().1, 0, "a grant without a bus to use it on");
        assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);
        assert!(*app.follower.admitted().borrow() > 0, "it is admitted");

        // The Hub gets its bus: the follower goes there.
        let at = Arc::clone(&nats);
        hub.shows(move || beside(contract("bus_show"), &at, bus_at(address)));
        eventually("the bus is tried again", async || hub.asked().1 >= 3).await;
        assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);
        app.hears(Heard::Tasks(TasksInvalidation::List)).await;
    }
    assert!(!nats.visited(), "a Hub without a bus led to NATS");
}

/// The Hub is asked for a bus more often than the app polls. That does not put the poll off.
#[tokio::test(start_paused = true)]
async fn a_hub_that_never_offers_a_bus_is_polled_on_time() {
    let hub = Hub::new(
        || {
            let mut answer = contract("bus_show");
            answer.1["data"]["bus"] = Value::Null;
            answer
        },
        || panic!("a grant without a bus to use it on"),
    );
    let timing = Timing {
        longest_retry: RETRY,
        poll: RETRY * 2,
        ..Timing::default()
    };
    let mut app = App::follow(&hub, timing);
    for _ in 0..5 {
        let polled = app.hears(Heard::Tasks(TasksInvalidation::List));
        let late = timing.poll + Duration::from_secs(1);
        timeout(late, polled).await.expect("a poll is late");
    }
    assert!(hub.asked().0 >= 5, "the Hub is asked again and again");
}

// With a real `orbit-bus`.

/// A fleet's root CA and the Hub's key.
struct Fleet {
    root: String,
    issuer: Issuer<'static, KeyPair>,
    hub_key: SigningKey,
    folder: tempfile::TempDir,
}

/// A running `orbit-bus`.
struct Server {
    process: Child,
    address: SocketAddr,
}

impl Server {
    /// Stops it as systemd does: it says goodbye to its clients.
    async fn stop(mut self) {
        let told = Command::new("kill")
            .arg(self.process.id().to_string())
            .status();
        assert!(told.unwrap().success());
        timeout(SOON, async {
            while self.process.try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("orbit-bus does not stop");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

fn free_address() -> SocketAddr {
    let free = UdpSocket::bind("127.0.0.1:0").unwrap();
    free.local_addr().unwrap()
}

impl Fleet {
    fn new() -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
        Self {
            root: params.self_signed(&key).unwrap().pem(),
            issuer: Issuer::new(params, key),
            hub_key: SigningKey::from_bytes(&[3; 32]),
            folder: tempfile::tempdir().unwrap(),
        }
    }

    /// A certificate for `principal` and its key, PEM.
    fn leaf(&self, principal: &Principal) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let name = principal.certificate_name().unwrap();
        let mut params = CertificateParams::new(vec![name, "127.0.0.1".into()]).unwrap();
        params.extended_key_usages = vec![
            ExtendedKeyUsagePurpose::ServerAuth,
            ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let certificate = params.signed_by(&key, &self.issuer).unwrap();
        (certificate.pem(), key.serialize_pem())
    }

    fn serve(&self, address: SocketAddr) -> Server {
        let program = std::env::var_os("ORBIT_TEST_BUS_SERVER")
            .expect("ORBIT_TEST_BUS_SERVER names no orbit-bus");
        let (certificate, key) = self.leaf(&Principal::Bus("one".into()));
        let config = json!({
            "certificate": certificate, "key": key, "root": self.root, "listen": address,
        });
        let file = self
            .folder
            .path()
            .join(format!("bus-{}.json", address.port()));
        std::fs::write(&file, config.to_string()).unwrap();
        let process = Command::new(program)
            .env("ORBIT_BUS_CONFIG", &file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Server { process, address }
    }

    /// The Hub on the bus at `address`, which lets the user in from then on.
    async fn hub(&self, address: SocketAddr) -> Client {
        let (certificate, key) = self.leaf(&Principal::Hub);
        let hub = Client::start(Config {
            endpoints: vec![format!("quic://{address}").parse().unwrap()],
            root: self.root.clone(),
            credentials: Credentials::Certificate { certificate, key },
            tuning: Tuning::default(),
        })
        .unwrap();
        let connected = timeout(SOON, hub.connected()).await;
        assert!(connected.is_ok(), "{:?}", hub.status().borrow().last_error);
        self.admit(&hub, 1, true).await;
        hub
    }

    /// Lets the user in, or cuts it off.
    async fn admit(&self, hub: &Client, version: u64, admitted: bool) {
        let mut principals = BTreeMap::new();
        if admitted {
            principals.insert(Principal::ConnUser(USER.into()), fleet::user_acl());
        }
        let directory = Directory {
            version,
            principals,
            hub_keys: BTreeSet::from([self.hub_key.verifying_key().to_bytes()]),
        };
        let stamp = directory.stamp();
        let update = Update::Snapshot(directory);
        let synced = hub.sync_directory(stamp, &update).await.unwrap();
        assert_eq!(synced, Synced::Holds(stamp));
    }

    /// The contract's `case` for the bus at `address`.
    fn show(&self, case: &str, address: SocketAddr) -> (u16, Value) {
        let mut answer = contract(case);
        let bus = &mut answer.1["data"]["bus"];
        bus["endpoints"] = json!([format!("quic://{address}")]);
        bus["root"] = json!(self.root);
        answer
    }

    /// The contract's `case` with a real ticket for the user.
    fn grant(&self, case: &str, id: u8, seconds: u64) -> (u16, Value) {
        let expires_at = now() + seconds;
        let ticket = Claims {
            id: Id([id; 16]),
            user: USER.into(),
            generation: [0; 16],
            issued_at: i64::try_from(now()).unwrap(),
            expires_at: i64::try_from(expires_at).unwrap(),
        }
        .sign(&self.hub_key);
        let mut answer = contract(case);
        answer.1["data"]["expires_at"] = json!(expires_at);
        answer.1["data"]["ticket"] = json!(URL_SAFE_NO_PAD.encode(ticket));
        answer
    }
}

async fn tell(hub: &Client, notice: Value) {
    hub.publish(fleet::CONN_EVENTS, notice.to_string().into())
        .await
        .unwrap();
}

/// The app's connections, by their id.
async fn apps(hub: &Client) -> Vec<String> {
    let report: Report = timeout(SOON, hub.inspect()).await.unwrap().unwrap();
    let user = Principal::ConnUser(USER.into()).to_string();
    let own = report.connections.iter().filter(|c| c.principal == user);
    own.map(|c| c.connection_id.to_string()).collect()
}

/// A Hub with the bus alone: every change is heard as today, and nothing else asks for a read.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_notices_give_todays_events_without_a_poll() {
    let fleet = Arc::new(Fleet::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let address = server.address;
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let hub = Hub::new(
        move || shows.show("bus_only_show", address),
        move || grants.grant("bus_only_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let asked = hub.asked();
    app.hears_nothing().await;

    let fleet_changed = Heard::App(OrbitRealtimeEvent::FleetChanged);
    for (notice, expected) in [
        (
            json!({"type": "task.updated", "id": 4, "task_id": 4}),
            Heard::Tasks(TasksInvalidation::Task(4)),
        ),
        (
            json!({"type": "tasks.updated", "id": null}),
            Heard::Tasks(TasksInvalidation::List),
        ),
        (json!({"type": "node.updated", "id": 1}), fleet_changed),
        (json!({"type": "instance.deleted", "id": 1}), fleet_changed),
        (
            json!({"type": "conn.profile.updated", "id": null}),
            Heard::App(OrbitRealtimeEvent::ProfileChanged),
        ),
        (
            json!({"type": "pull_request.invalidated", "id": 1}),
            Heard::App(OrbitRealtimeEvent::PullRequestsInvalidated),
        ),
        (
            json!({"type": "annotation.invalidated", "id": 1}),
            Heard::App(OrbitRealtimeEvent::AnnotationsInvalidated),
        ),
    ] {
        tell(&hub_client, notice.clone()).await;
        assert_eq!(app.heard().await, expected, "{notice}");
    }
    // One this client cannot read still says that something changed.
    tell(&hub_client, json!("from a later Hub")).await;
    app.reads_everything().await;
    app.hears_nothing().await;
    assert_eq!(hub.asked(), asked, "a live follower asked the Hub again");
}

/// A Hub without a bus is polled, and followed once it has one and a ticket for it. NATS, which it still
/// names, stays out of it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_a_hub_without_a_bus_is_polled_until_it_offers_one() {
    let fleet = Arc::new(Fleet::new());
    let nats = Nats::new();
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let (address, url) = (server.address, nats.url());
    let offers = Arc::new(Mutex::new(false));
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let offered = Arc::clone(&offers);
    let hub = Hub::new(
        move || {
            let mut answer = shows.show("bus_show", address);
            answer.1["data"]["url"] = json!(url);
            if !*lock(&offered) {
                answer.1["data"]["bus"] = Value::Null;
            }
            answer
        },
        move || grants.grant("ticket_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Polling).await;
    for _ in 0..2 {
        app.hears(Heard::Tasks(TasksInvalidation::List)).await;
    }
    assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);
    assert_eq!(hub.asked().1, 0, "a grant without a bus to use it on");

    *lock(&offers) = true;
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    assert_eq!(apps(&hub_client).await.len(), 1);
    app.hears_nothing().await;
    tell(&hub_client, json!({"type": "task.updated", "id": 5})).await;
    let task = Heard::Tasks(TasksInvalidation::Task(5));
    assert_eq!(app.heard().await, task);
    assert!(!nats.visited(), "a Hub without a bus led to NATS");
}

/// Whatever the app may have missed, it reads again: over one connection, and never over NATS.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_restart_hub_restart_and_move_each_read_everything() {
    let fleet = Arc::new(Fleet::new());
    let nats = Arc::new(Nats::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let place = Arc::new(Mutex::new(server.address));
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let (at, url) = (Arc::clone(&place), nats.url());
    let hub = Hub::new(
        move || {
            let mut answer = shows.show("bus_show", *lock(&at));
            answer.1["data"]["url"] = json!(url);
            answer
        },
        move || grants.grant("ticket_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let first = apps(&hub_client).await;
    assert_eq!(first.len(), 1);
    app.hears_nothing().await;

    // The Hub restarts. The connection stays, and what the Hub did meanwhile is read.
    drop(hub_client);
    app.hears_nothing().await;
    let hub_client = fleet.hub(server.address).await;
    app.reads_everything().await;
    assert_eq!(apps(&hub_client).await, first);
    assert_eq!(*app.status.borrow(), TasksLiveStatus::Live);
    app.hears_nothing().await;

    // The bus restarts at its address.
    let address = server.address;
    server.stop().await;
    app.is(TasksLiveStatus::Polling).await;
    app.hears(Heard::Tasks(TasksInvalidation::List)).await;
    drop(hub_client);
    let server = fleet.serve(address);
    let hub_client = fleet.hub(address).await;
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    assert_eq!(apps(&hub_client).await.len(), 1);
    app.hears_nothing().await;

    // The bus moves.
    let next = fleet.serve(free_address());
    let next_hub = fleet.hub(next.address).await;
    *lock(&place) = next.address;
    server.stop().await;
    app.reads_everything().await;
    app.is(TasksLiveStatus::Live).await;
    assert_eq!(apps(&next_hub).await.len(), 1);
    app.hears_nothing().await;
    tell(&next_hub, json!({"type": "task.updated", "id": 5})).await;
    let task = Heard::Tasks(TasksInvalidation::Task(5));
    assert_eq!(app.heard().await, task);
    assert!(!nats.visited(), "a bus that is offered led to NATS");
}

/// A node takes the bus role from a configured bus, which nobody stops: the Hub leaves it and goes to
/// the next one. The former server keeps the app, so only the Hub's leave tells that the bus moved.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_move_is_followed_while_the_former_server_keeps_running() {
    let fleet = Arc::new(Fleet::new());
    let nats = Arc::new(Nats::new());
    let mut former = fleet.serve(free_address());
    let former_hub = fleet.hub(former.address).await;
    // Where the Hub says the bus is; nowhere while it is on none.
    let place = Arc::new(Mutex::new(Some(former.address)));
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let (at, url) = (Arc::clone(&place), nats.url());
    let hub = Hub::new(
        move || {
            let place = *lock(&at);
            let mut answer = shows.show("bus_show", place.unwrap_or_else(free_address));
            answer.1["data"]["url"] = json!(url);
            if place.is_none() {
                answer.1["data"]["bus"] = Value::Null;
            }
            answer
        },
        // No ticket is due for renewal in this test.
        move || grants.grant("ticket_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    app.hears_nothing().await;

    let next = fleet.serve(free_address());
    let asked = hub.asked().0;
    *lock(&place) = None;
    drop(former_hub);
    eventually("the Hub is asked where its bus is", async || {
        hub.asked().0 > asked
    })
    .await;
    let next_hub = fleet.hub(next.address).await;
    *lock(&place) = Some(next.address);
    app.reads_everything().await;
    app.is(TasksLiveStatus::Live).await;
    assert_eq!(apps(&next_hub).await.len(), 1);
    app.hears_nothing().await;
    tell(&next_hub, json!({"type": "task.updated", "id": 5})).await;
    let task = Heard::Tasks(TasksInvalidation::Task(5));
    assert_eq!(app.heard().await, task);
    app.hears_nothing().await;

    // The former server ran all along, and the app left it.
    assert!(former.process.try_wait().unwrap().is_none());
    let former_hub = fleet.hub(former.address).await;
    assert_eq!(apps(&former_hub).await, [""; 0]);
    assert!(!nats.visited(), "a bus that moves led to NATS");
}

/// A Hub that restarts offers no bus until it is on it again. That is no reason to leave the bus, unless
/// it lasts.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_hub_restart_keeps_the_connection_until_the_bus_is_really_gone() {
    let fleet = Arc::new(Fleet::new());
    let nats = Arc::new(Nats::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let address = server.address;
    let offers = Arc::new(Mutex::new(true));
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let (offered, url) = (Arc::clone(&offers), nats.url());
    let hub = Hub::new(
        move || {
            let mut answer = shows.show("bus_show", address);
            answer.1["data"]["url"] = json!(url);
            if !*lock(&offered) {
                answer.1["data"]["bus"] = Value::Null;
            }
            answer
        },
        move || grants.grant("ticket_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let first = apps(&hub_client).await;
    app.hears_nothing().await;

    let asked = hub.asked().0;
    *lock(&offers) = false;
    drop(hub_client);
    eventually("the Hub is asked", async || hub.asked().0 >= asked + 2).await;
    let hub_client = fleet.hub(address).await;
    *lock(&offers) = true;
    app.reads_everything().await;
    assert_eq!(apps(&hub_client).await, first, "it connected again");
    assert_eq!(*app.status.borrow(), TasksLiveStatus::Live);
    app.hears_nothing().await;
    let settled = hub.asked();
    app.hears_nothing().await;
    assert_eq!(hub.asked(), settled, "it asks on although the Hub is back");

    // The fleet gives its bus up, and nobody stops the server. The app stays for a while, then leaves.
    *lock(&offers) = false;
    drop(hub_client);
    let gone = Instant::now();
    app.is(TasksLiveStatus::Polling).await;
    assert!(gone.elapsed() >= quick().unoffered, "it left at once");
    for _ in 0..2 {
        app.hears(Heard::Tasks(TasksInvalidation::List)).await;
    }
    let hub_client = fleet.hub(address).await;
    eventually("the app left the bus", async || {
        apps(&hub_client).await.is_empty()
    })
    .await;
    assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);

    // Once the Hub offers its bus again, the app is back.
    *lock(&offers) = true;
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let second = apps(&hub_client).await;
    assert!(second.len() == 1 && second != first, "{second:?}");
    app.hears_nothing().await;
    assert!(!nats.visited(), "a bus that is gone led to NATS");
}

/// The connection outlives its first ticket, and no ticket is logged or shown on the way.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_tickets_are_renewed_on_the_connection_and_never_logged() {
    capture_log();
    let fleet = Arc::new(Fleet::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let address = server.address;
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let tickets = Arc::new(Mutex::new(Vec::new()));
    let given = Arc::clone(&tickets);
    let hub = Hub::new(
        move || shows.show("bus_show", address),
        move || {
            let mut given = lock(&given);
            let id = u8::try_from(given.len()).unwrap();
            let answer = grants.grant("ticket_grant", id, 3);
            let ticket = answer.1["data"]["ticket"].as_str().unwrap();
            given.push(ticket.to_owned());
            answer
        },
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    let first = apps(&hub_client).await;
    app.reads_everything().await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(apps(&hub_client).await, first, "it connected again");
    assert_eq!(app.drain(Duration::from_millis(400)).await, []);
    assert!(lock(&tickets).len() >= 3);

    server.stop().await;
    app.is(TasksLiveStatus::Polling).await;
    eventually("the lost connection is logged", async || {
        lock(&LOG.0).contains("the bus connection ended")
    })
    .await;
    let shown = format!("{:?}", app.follower);
    let logged = lock(&LOG.0).clone();
    let secret = |text: &str| {
        for ticket in lock(&tickets).iter() {
            assert!(!text.contains(ticket.as_str()), "a ticket is shown");
            let bytes = URL_SAFE_NO_PAD.decode(ticket).unwrap();
            assert!(!text.contains(&format!("{bytes:?}")), "a ticket is shown");
        }
        assert!(!text.contains("fixture-token"), "a token is shown");
    };
    secret(&logged);
    secret(&shown);
}

/// The first grants have no ticket. Later the Hub cuts the device off, and lets it in again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_a_late_ticket_a_revocation_and_a_refresh_leave_one_follower() {
    let fleet = Arc::new(Fleet::new());
    let nats = Nats::new();
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let (address, url) = (server.address, nats.url());
    let shows = Arc::clone(&fleet);
    let hub = Hub::new(
        move || {
            let mut answer = shows.show("bus_show", address);
            answer.1["data"]["url"] = json!(url);
            answer
        },
        || granted("grant"),
    );
    let mut app = App::follow(&hub, quick());
    eventually("it asks for a ticket again", async || hub.asked().1 >= 3).await;
    assert_eq!(*app.status.borrow_and_update(), TasksLiveStatus::Polling);
    let grants = Arc::clone(&fleet);
    let ticket = move || grants.grant("ticket_grant", 1, 900);
    hub.grants(ticket.clone());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;

    hub.grants(|| contract("access_required"));
    fleet.admit(&hub_client, 2, false).await;
    eventually("the refusal", async || !lock(&app.refusals).is_empty()).await;
    assert_eq!(*lock(&app.refusals), [TasksErrorReason::AccessRequired]);
    app.drain(Duration::from_millis(100)).await;
    let asked = hub.asked();
    app.hears_nothing().await;
    assert_eq!(
        hub.asked(),
        asked,
        "a Hub that refused the device was asked"
    );
    assert_eq!(*app.status.borrow_and_update(), TasksLiveStatus::Polling);

    fleet.admit(&hub_client, 3, true).await;
    hub.grants(ticket);
    app.hears_nothing().await;
    app.follower.retry_after_access_refresh();
    app.follower.retry_after_access_refresh();
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    assert_eq!(apps(&hub_client).await.len(), 1);
    assert_eq!(hub.asked(), (asked.0 + 1, asked.1 + 1));
    app.hears_nothing().await;
    assert_eq!(lock(&app.refusals).len(), 1);
    assert!(!nats.visited(), "a bus that is offered led to NATS");
    drop(app);
    eventually("the app left the bus", async || {
        apps(&hub_client).await.is_empty()
    })
    .await;
}

/// A follower that hears the bus leaves it once another request met the Hub's refusal.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_a_refusal_met_elsewhere_leaves_the_bus_until_a_retry() {
    let fleet = Arc::new(Fleet::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let address = server.address;
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let hub = Hub::new(
        move || shows.show("bus_show", address),
        move || grants.grant("ticket_grant", 1, 900),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let asked = hub.asked();

    let attempt = app.follower.attempt();
    app.follower
        .refused(attempt, TasksErrorReason::AccessRequired);
    app.is(TasksLiveStatus::Polling).await;
    eventually("the app left the bus", async || {
        apps(&hub_client).await.is_empty()
    })
    .await;
    app.hears_nothing().await;
    assert_eq!(hub.asked(), asked);
    assert_eq!(*lock(&app.refusals), [TasksErrorReason::AccessRequired]);

    app.follower.retry_after_access_refresh();
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    assert_eq!(hub.asked(), (asked.0 + 1, asked.1 + 1));
    assert_eq!(apps(&hub_client).await.len(), 1);
}

/// A way to the bus at `server` that can go silent: it drops what comes and tells nobody.
fn silenceable(server: SocketAddr) -> (SocketAddr, watch::Sender<bool>) {
    let entry = UdpSocket::bind("127.0.0.1:0").unwrap();
    entry.set_nonblocking(true).unwrap();
    let address = entry.local_addr().unwrap();
    let (silent, silence) = watch::channel(false);
    tokio::spawn(async move {
        let entry = Arc::new(tokio::net::UdpSocket::from_std(entry).unwrap());
        let mut ways: BTreeMap<SocketAddr, Arc<tokio::net::UdpSocket>> = BTreeMap::new();
        let mut packet = [0; 65_536];
        loop {
            let (length, from) = entry.recv_from(&mut packet).await.unwrap();
            let way = match ways.entry(from) {
                Entry::Occupied(way) => way.into_mut(),
                Entry::Vacant(new) => {
                    let way = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
                    way.connect(server).await.unwrap();
                    let back = Arc::clone(&way);
                    let (entry, silence) = (Arc::clone(&entry), silence.clone());
                    tokio::spawn(async move {
                        let mut packet = [0; 65_536];
                        while let Ok(length) = back.recv(&mut packet).await {
                            if !*silence.borrow() {
                                let _ = entry.send_to(&packet[..length], from).await;
                            }
                        }
                    });
                    new.insert(way)
                }
            };
            if !*silence.borrow() {
                let _ = way.send(&packet[..length]).await;
            }
        }
    });
    (address, silent)
}

/// The network goes away without a word, as when the computer sleeps or its VPN changes, for longer
/// than the ticket lasts. Neither the Hub nor the bus answers. Once both can be reached the follower
/// is live again by itself, with a new ticket and everything read again.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires ORBIT_TEST_BUS_SERVER"]
async fn live_bus_a_silent_network_and_an_expired_ticket_end_live_again() {
    let fleet = Arc::new(Fleet::new());
    let server = fleet.serve(free_address());
    let hub_client = fleet.hub(server.address).await;
    let (address, silent) = silenceable(server.address);
    let reachable = silent.subscribe();
    let (shows, grants) = (Arc::clone(&fleet), Arc::clone(&fleet));
    let hub = Hub::new(
        move || {
            if *reachable.borrow() {
                return (503, json!({}));
            }
            shows.show("bus_show", address)
        },
        move || grants.grant("ticket_grant", 1, 5),
    );
    let mut app = App::follow(&hub, quick());
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    let before = apps(&hub_client).await;
    assert_eq!(before.len(), 1);

    silent.send_replace(true);
    app.is(TasksLiveStatus::Polling).await;
    let (asked, granted) = hub.asked();
    // The ticket ended by now: the bus notices a silent client only after more than its time.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*app.status.borrow(), TasksLiveStatus::Polling);
    assert!(hub.asked().0 > asked, "the Hub is asked again and again");
    assert_eq!(hub.asked().1, granted, "no ticket came meanwhile");

    silent.send_replace(false);
    app.is(TasksLiveStatus::Live).await;
    app.reads_everything().await;
    assert!(hub.asked().1 > granted, "it needed a new ticket");
    eventually("one new connection is left", async || {
        let now = apps(&hub_client).await;
        now.len() == 1 && now != before
    })
    .await;
}
