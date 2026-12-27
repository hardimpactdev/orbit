//! The Hub on a real message bus: what it sends its nodes and people's apps, and whom the bus lets in.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use orbit_bus_client::client::{Delivery, Event};
use orbit_bus_client::{Client, Credentials};
use orbit_bus_proto::ticket::Claims;
use orbit_bus_proto::{Id, Refusal, fleet, order};
use orbit_proto::node_key::{Certify, NodeKey};
use orbit_proto::{ActionResult, Order, action};
use serde_json::{Value, json};

use crate::api::tests::{SERVING_IP, SERVING_NODE, finished, state};
use crate::{AppState, db, live_bus::LiveBus, operations};

const LIMIT: Duration = Duration::from_secs(10);

fn with_access_hook() -> Application {
    crate::app::testing_with(|state| *state = crate::app::with_realtime_access_hook(state.clone()))
}

/// The credentials of the app of `user`, as `realtime:auth` signs them.
async fn ticket(s: &AppState, user: &str) -> Credentials {
    let now = Utc::now().timestamp();
    let claims = Claims {
        id: Id(*uuid::Uuid::new_v4().as_bytes()),
        user: user.into(),
        generation: s.access.user(user).await.unwrap().unwrap_or_default(),
        issued_at: now,
        expires_at: now + 900,
    };
    Credentials::Ticket(claims.sign(&db::hub_key::signing_key().await.unwrap()))
}

async fn refused(client: &Client) -> bool {
    tokio::time::timeout(Duration::from_millis(500), client.connected())
        .await
        .is_err()
}

/// The order is signed for its node, a lost answer brings the same order again, and its result comes back.
#[laravel::test(app = crate::app::testing)]
async fn an_order_reaches_its_node_signed_and_comes_again_after_a_lost_answer(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let agent = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
    let seen: Arc<Mutex<Vec<order::Order>>> = Arc::default();
    let orders = Arc::clone(&seen);
    let _serving = agent
        .serve_calls(&fleet::to_node("beast", fleet::ORDER), move |request| {
            let orders = Arc::clone(&orders);
            async move {
                let now = Utc::now().timestamp();
                let taken = order::Order::verify(&request.payload, &hub.to_bytes(), "beast", now)?;
                let mut orders = orders.lock().unwrap();
                // Its first check-in brings the node other work too.
                let ours = taken.kind == action::PING;
                if ours {
                    orders.push(taken);
                }
                if ours && orders.len() == 1 {
                    return Err(Refusal::new(
                        orbit_proto::ORDER_UNAVAILABLE,
                        "send it again",
                    ));
                }
                let result = ActionResult::success(uuid::Uuid::nil(), json!({"pong": true}));
                Ok(serde_json::to_vec(&result).unwrap().into())
            }
        })
        .await
        .unwrap();
    let sent = Order {
        id: "11111111-1111-4111-8111-111111111111.ping.0".into(),
        kind: action::PING.into(),
        params: json!({"password": "hunter2"}),
        expires_at: Utc::now() + chrono::TimeDelta::minutes(5),
    };
    let result = tokio::time::timeout(LIMIT, s.bus.send("beast", &sent, LIMIT))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.output, json!({"pong": true}));
    let seen = seen.lock().unwrap();
    let ids: Vec<_> = seen.iter().map(|order| order.order_id.as_str()).collect();
    assert_eq!(ids, [&*sent.id; 2]);
    for order in &*seen {
        assert_eq!(
            (order.order_id.as_str(), order.node.as_str()),
            (sent.id.as_str(), "beast")
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&order.params).unwrap(),
            sent.params
        );
    }
}

/// A rekeyed node is cut off, and neither its former key nor its former certificate lets it in again.
#[laravel::test(app = with_access_hook)]
async fn a_new_key_ends_the_nodes_connection_and_its_certificate(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let former = NodeKey::generate().unwrap();
    let agent = live.enroll(&s, "beast", &former).await;
    // It connects again by itself, with the certificate it has.
    crate::presence::test_heartbeat("beast", Utc::now())
        .await
        .unwrap();
    let response = app
        .post("/api/v1/nodes/beast/credentials")
        .with_ip(SERVING_IP)
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert!(refused(&agent).await, "the former certificate is revoked");

    let seed: Value = serde_json::from_str(&response.text()).unwrap();
    let seed = seed["credentials"]["node_seed"].as_str().unwrap();
    let key = NodeKey::from_seed(seed).unwrap();
    let again = live.node(&s, "beast", &key).await;
    tokio::time::timeout(LIMIT, again.connected())
        .await
        .unwrap();
}

/// What the bus did not confirm counts there soon anyway, though nobody asks again. Until then the caller is told that it
/// does not, and gets no new key.
#[laravel::test(app = with_access_hook)]
async fn a_revocation_the_bus_did_not_confirm_is_reported_and_made_up_for(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let agent = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    // Callers that gave up at any point, or never heard the bus's answer.
    let client = s.bus.client().unwrap();
    for n in 0..40 {
        let node = format!("n{n}");
        db::insert_node(&node, "10.44.0.6", &[], Utc::now())
            .await
            .unwrap();
        db::set_node_key(&node, &format!("key-{n}")).await.unwrap();
        let limit = Duration::from_micros(n * 100);
        let _ = tokio::time::timeout(limit, s.access.sync(&client)).await;
    }
    orbit_hub_core::bus_link::sync(&s).await.unwrap();
    assert!(!refused(&agent).await);

    // The records change, and nobody tells the bus but the Hub itself.
    let key = NodeKey::generate().unwrap();
    db::set_node_key("beast", &key.public()).await.unwrap();
    s.access.unconfirmed();
    let mut status = agent.status();
    let cut = status.wait_for(|status| status.connected.is_none());
    tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();

    client.close().await;
    let key = NodeKey::generate().unwrap();
    db::set_node_key("beast", &key.public()).await.unwrap();
    let error = orbit_hub_core::bus_link::revoked(&s, "beast")
        .await
        .unwrap_err();
    assert_eq!(error.code, "node_access.revoke_failed");
}

/// Whoever changes the records may give up at any moment after the commit, or never tell the bus at all, as an operation that
/// fails. The Hub does it alone then, with no other request.
#[laravel::test(app = with_access_hook)]
async fn a_change_its_caller_abandoned_counts_on_the_bus(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    let cut = async |client: &Client| {
        let mut status = client.status();
        let cut = status.wait_for(|status| status.connected.is_none());
        tokio::time::timeout(LIMIT, cut).await.unwrap().unwrap();
        assert!(refused(client).await);
    };
    for sync_begins in [true, false] {
        let agent = live
            .enroll(&s, "beast", &NodeKey::generate().unwrap())
            .await;
        let new = NodeKey::generate().unwrap().public();
        db::set_node_key("beast", &new).await.unwrap();
        if sync_begins {
            let mut syncing = Box::pin(orbit_hub_core::bus_link::sync(&s));
            assert!(futures::poll!(&mut syncing).is_pending());
            drop(syncing);
        }
        cut(&agent).await;
    }

    // A grant, and what takes a node's key away without telling anybody.
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let laptop = live.dial(ticket(&s, "laptop").await);
    tokio::time::timeout(LIMIT, laptop.connected())
        .await
        .unwrap();
    db::access::remove_grant("laptop", SERVING_NODE)
        .await
        .unwrap();
    cut(&laptop).await;
    let agent = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    db::node_removal::end_identity("beast").await.unwrap();
    cut(&agent).await;
}

/// An enrollment that never finished is made again, and fails. The agent of the first one is cut off before the login of the
/// second, and nobody is on the bus after it.
#[laravel::test(app = with_access_hook)]
async fn a_failed_enrollment_leaves_nobody_on_the_bus(app: Application) {
    let login = Arc::new(tokio::sync::Notify::new());
    let bootstrap = Arc::new(crate::bootstrap::testing::FakeBootstrap {
        gate: Some(Arc::clone(&login)),
        ..Default::default()
    });
    let mut s: AppState = (*state(&app).await).clone();
    s.bootstrap = bootstrap.clone();
    s.node_add_timeout = chrono::TimeDelta::zero();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let former = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    // What the admission of `node:add` commits.
    let settings = orbit_proto::RoleSettings::default();
    let address = Some("10.44.0.5");
    db::reenroll_node_with_settings("beast", "10.44.0.5", &[], &settings, address, Utc::now())
        .await
        .unwrap();
    let target: crate::bootstrap::Target = serde_json::from_value(json!({
        "name": "beast", "host": "10.44.0.5", "ssh_port": 22, "ssh_user": "root",
        "ssh_key": "hub", "ssh_host_fingerprint": "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU",
        "login_user": "orbit", "http_port": 80, "https_port": 443, "harden_ssh": true,
    }))
    .unwrap();
    let input = serde_json::to_value(&target).unwrap();
    let now = Utc::now();
    let enroll = move |s| operations::node_add(s, target, now, now);
    let operation = operations::start(&s, "beast", "node.add", input, enroll)
        .await
        .unwrap();
    let logs_in = async {
        while bootstrap.targets.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, logs_in).await.unwrap();
    assert!(former.status().borrow().connected.is_none());
    login.notify_one();
    let done = finished(&state(&app).await, &operation.id.to_string()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(refused(&former).await);

    // The key it issued came as far as the bus, and counts there no more.
    let issued = bootstrap.seeds.lock().unwrap()[0].clone();
    assert!(!issued.is_empty());
    let report = s.bus.client().unwrap().inspect().await.unwrap();
    let directory = report.directory.unwrap();
    assert_eq!(directory.principals, 1, "only the Hub's own person");
}

/// The report of a node was on its way while the node got a new key. The bus let it through with the former one.
#[laravel::test(app = with_access_hook)]
async fn a_report_says_with_which_credentials_its_node_came(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let heard: Arc<Mutex<Vec<_>>> = Arc::default();
    let told = Arc::clone(&heard);
    s.asks.on_credential("state", move |_, generation, _| {
        told.lock().unwrap().push(generation);
        async { Ok::<_, orbit_hub_core::asks::Failure>(()) }
    });
    let mut expected = Vec::new();
    for _ in 0..2 {
        let key = NodeKey::generate().unwrap();
        let agent = live.enroll(&s, "beast", &key).await;
        let subject = fleet::to_hub("state", "beast");
        agent.call(&subject, "{}".into(), LIMIT).await.unwrap();
        expected.push(db::bus_access::node_generation(&key.public()));
    }
    assert_eq!(*heard.lock().unwrap(), expected);
}

/// The Hub knew the caller by its address when the request came in. The machine that has the node's identity by the time the
/// ticket is signed may be another one, or the bus may not know of it yet.
#[laravel::test(app = with_access_hook)]
async fn a_ticket_is_only_for_the_machine_that_asked(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let _live = LiveBus::start(&s).await;
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    orbit_hub_core::bus_link::sync(&s).await.unwrap();
    let ask = async || {
        let response = app
            .post("/api/v1/realtime/auth")
            .with_ip([10, 44, 0, 13])
            .await;
        let body: Value = serde_json::from_str(&response.text()).unwrap();
        (response.status(), body["error"]["code"].clone())
    };
    assert_eq!(ask().await.0, StatusCode::OK);

    // An identity change holds this while it runs, and the request waits for it.
    let changing = s.locks.claim_revoking(["laptop"]).await.unwrap();
    let change = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        db::node_settings::set_wireguard_key("laptop", "another machine's")
            .await
            .unwrap();
        orbit_hub_core::bus_link::sync(&s).await.unwrap();
        drop(changing);
    };
    let (answer, ()) = tokio::join!(ask(), change);
    assert_eq!(
        answer,
        (StatusCode::FORBIDDEN, json!("peer.identity_unknown"))
    );
    assert_eq!(ask().await.0, StatusCode::OK, "the new machine gets one");

    // The change is committed, and the bus has not confirmed it.
    db::node_settings::set_wireguard_key("laptop", "a third one's")
        .await
        .unwrap();
    assert_eq!(
        ask().await,
        (StatusCode::SERVICE_UNAVAILABLE, json!("bus.unavailable"))
    );
    orbit_hub_core::bus_link::sync(&s).await.unwrap();
    assert_eq!(ask().await.0, StatusCode::OK);
}

/// Every live log the Hub may follow stands still. Calls go on meanwhile, and one log more is refused. The logs that nobody
/// reads any more end at their source, and the one that is read goes on.
#[laravel::test(app = crate::app::testing)]
async fn logs_nobody_reads_end_and_hold_nothing_up(app: Application) {
    use futures::StreamExt as _;
    use orbit_bus_client::link::STREAM_WINDOW;
    use orbit_hub_core::logs::{MAX_FOLLOWS, follow};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    let running = Arc::new(());
    let sent: Arc<[AtomicUsize; MAX_FOLLOWS]> = Arc::default();
    let mut agents = Vec::new();
    for node in ["a", "b", "c"] {
        db::insert_node(node, "10.44.0.5", &[], Utc::now())
            .await
            .unwrap();
        let agent = live.enroll(&s, node, &NodeKey::generate().unwrap()).await;
        let (alive, sent) = (Arc::clone(&running), Arc::clone(&sent));
        let logs = agent
            .serve_logs(&fleet::to_node(node, fleet::LOG), move |request, log| {
                let (alive, sent) = (Arc::clone(&alive), Arc::clone(&sent));
                async move {
                    let _alive = alive;
                    let request: Value = serde_json::from_slice(&request.payload).unwrap();
                    let n = usize::try_from(request["source"].as_u64().unwrap()).unwrap();
                    let lines = [&*"x".repeat(60_000)];
                    let frame = json!({"event": "log.lines", "data": {"lines": lines}});
                    let mut next = axum::body::Bytes::new();
                    loop {
                        let size = next.len();
                        if log.send(next).await.is_err() {
                            return Ok(());
                        }
                        sent[n].fetch_add(size, Ordering::SeqCst);
                        next = frame.to_string().into();
                    }
                }
            })
            .await
            .unwrap();
        let echo = agent
            .serve_calls(&fleet::to_node(node, fleet::RPC), async |request| {
                Ok(request.payload)
            })
            .await
            .unwrap();
        agents.push((agent, logs, echo));
    }
    // One for the test and one for each service.
    let idle = Arc::strong_count(&running);
    let open = async |s: &AppState, n: usize| {
        let node = ["a", "b", "c"][n % 3];
        follow(s, node, json!(n), 5, Vec::new(), "logs_failed").await
    };
    // A line now and then is far less than a log has. It stands still, and is not lost however long the calls take.
    let leave = Arc::new(AtomicBool::new(false));
    let slow = (0..MAX_FOLLOWS).map(|n| {
        let (s, leave) = (s.clone(), Arc::clone(&leave));
        laravel::task::spawn(async move {
            let mut log = open(&s, n).await.unwrap().into_body().into_data_stream();
            while !leave.load(Ordering::SeqCst) {
                assert!(log.next().await.unwrap().is_ok());
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            log
        })
    });
    let slow: Vec<_> = slow.collect();
    // What a log has on its way to the bus and from there to the Hub.
    let full = async {
        while sent
            .iter()
            .any(|sent| sent.load(Ordering::SeqCst) < 2 * STREAM_WINDOW)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT * 6, full).await.unwrap();
    let refused = open(&s, 0).await.unwrap_err();
    assert_eq!(refused.code, "log.limit");
    let client = s.bus.client().unwrap();
    for node in ["a", "b", "c"] {
        let subject = fleet::to_node(node, fleet::RPC);
        let answer = client.call(&subject, "on".into(), LIMIT).await;
        assert_eq!(answer.unwrap(), "on", "{node}");
    }
    assert_eq!(Arc::strong_count(&running), idle + MAX_FOLLOWS);

    leave.store(true, Ordering::SeqCst);
    let mut logs = futures::future::try_join_all(slow).await.unwrap();
    let (read, _unread) = logs.split_first_mut().unwrap();
    let ended = async {
        while Arc::strong_count(&running) > idle + 1 {
            assert!(read.next().await.unwrap().is_ok());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(LIMIT * 6, ended).await.unwrap();
    assert!(read.next().await.unwrap().is_ok(), "the one that is read");
    assert!(open(&s, 1).await.is_ok(), "there is room again");
}

/// The first lines of a quiet log fit into what waits for the client. One that never takes them loses the log all the same,
/// and one that took them keeps it.
#[laravel::test(app = crate::app::testing)]
async fn a_quiet_log_ends_when_nobody_takes_its_first_lines(app: Application) {
    use futures::StreamExt as _;
    use orbit_hub_core::logs::follow;

    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let agent = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    let running = Arc::new(());
    let alive = Arc::clone(&running);
    let _logs = agent
        .serve_logs(&fleet::to_node("beast", fleet::LOG), move |_, log| {
            let alive = Arc::clone(&alive);
            async move {
                let _alive = alive;
                let frame = json!({"event": "log.lines", "data": {"lines": ["one"]}});
                for part in [String::new(), frame.to_string()] {
                    if log.send(part.into()).await.is_err() {
                        return Ok(());
                    }
                }
                std::future::pending().await
            }
        })
        .await
        .unwrap();
    let idle = Arc::strong_count(&running);
    let open = async || follow(&s, "beast", json!({}), 5, Vec::new(), "logs_failed").await;
    let mut read = open().await.unwrap().into_body().into_data_stream();
    assert!(read.next().await.unwrap().is_ok());
    let _unread = open().await.unwrap();
    assert_eq!(Arc::strong_count(&running), idle + 2);
    let ended = async {
        while Arc::strong_count(&running) > idle + 1 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::time::timeout(LIMIT, ended).await.unwrap();
    let more = tokio::time::timeout(Duration::from_millis(500), read.next()).await;
    assert!(more.is_err(), "the log that was read goes on");
}

/// The Hub starts without the bus when that does not answer in time. Who turns out to be online later is news to the apps,
/// which read the Hub already.
#[laravel::test(app = crate::app::testing)]
async fn a_bus_that_comes_after_the_start_tells_the_apps_who_is_online(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let _agent = live
        .enroll(&s, "beast", &NodeKey::generate().unwrap())
        .await;
    // Until the node is there, with all that its coming brings.
    let online = async || {
        let online = async {
            while !s.presence.is_online("beast") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        };
        tokio::time::timeout(LIMIT, online).await.unwrap();
    };
    online().await;
    for (waits, told) in [(true, false), (false, true)] {
        s.presence.forget("beast");
        crate::realtime::drain(&s);
        let (ready, start) = tokio::sync::oneshot::channel();
        let start = waits.then_some(start);
        let (hub, client) = (s.clone(), s.bus.client().unwrap());
        let follow =
            laravel::task::spawn(
                async move { crate::presence::follow(&hub, &client, ready).await },
            );
        online().await;
        let events = crate::realtime::drain(&s);
        let news = |event: &Value| event["type"] == "node.updated" && event["id"] == "beast";
        assert_eq!(events.iter().any(news), told, "{events:?}");
        follow.abort();
        drop(start);
    }
}

/// Another machine takes the place of a person's: the app of the former one is cut off, and its ticket opens nothing.
#[laravel::test(app = with_access_hook)]
async fn a_new_identity_ends_the_former_apps_connection_and_ticket(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("laptop", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    orbit_hub_core::bus_link::sync(&s).await.unwrap();
    let former = ticket(&s, "laptop").await;
    let laptop = live.dial(former.clone());
    tokio::time::timeout(LIMIT, laptop.connected())
        .await
        .unwrap();

    let response = app
        .patch("/api/v1/nodes/laptop")
        .with_ip(SERVING_IP)
        .json(json!({"wireguard_ip": "10.44.0.14"}))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert!(refused(&laptop).await);
    assert!(refused(&live.dial(former)).await);
    let new = live.dial(ticket(&s, "laptop").await);
    tokio::time::timeout(LIMIT, new.connected()).await.unwrap();
}

/// A person's app hears what was committed, and what a rollback undid never. An end of its grant or its node cuts it off,
/// and its ticket opens nothing more.
#[laravel::test(app = with_access_hook)]
async fn an_app_hears_commits_until_its_grant_or_its_node_goes(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::access::insert_operator_node("laptop", "10.44.0.13", "macos", Utc::now())
        .await
        .unwrap();
    let stranger = live.dial(ticket(&s, "laptop").await);
    assert!(refused(&stranger).await, "it has no grant yet");
    crate::realtime::drain(&s);
    laravel::task::spawn(crate::realtime::run(s.clone()));

    for delete_node in [false, true] {
        // Once the route answers, the bus lets the app in.
        let response = app
            .put(format!("/api/v1/nodes/{SERVING_NODE}/access/laptop"))
            .with_ip(SERVING_IP)
            .await;
        assert!(response.status().is_success(), "{}", response.text());
        let credentials = ticket(&s, "laptop").await;
        let laptop = live.dial(credentials.clone());
        tokio::time::timeout(LIMIT, laptop.connected())
            .await
            .unwrap();
        assert!(laptop.subscribe("node.beast.order").await.is_err());
        let mut heard = laptop.subscribe("conn.events").await.unwrap();
        // The bus drops it: what the app hears below is each a notice of the Hub.
        laptop
            .publish("conn.events", "forged".into())
            .await
            .unwrap();

        let name = if delete_node { "second" } else { "first" };
        let undone: laravel::Result<()> = db::transaction(async |_| {
            db::insert_node("undone", "h", &[], Utc::now()).await?;
            Err(laravel::Error::msg("rolled back"))
        })
        .await;
        assert!(undone.is_err());
        db::insert_node(name, "h", &[], Utc::now()).await.unwrap();
        loop {
            let event = tokio::time::timeout(LIMIT, heard.next()).await.unwrap();
            let Event::Item(Delivery::Message { payload, .. }) = event.unwrap() else {
                continue;
            };
            let notice: Value = serde_json::from_slice(&payload).unwrap();
            assert_ne!(notice["id"], "undone");
            if notice == json!({"type": "node.created", "id": name}) {
                break;
            }
        }

        if delete_node {
            let response = app
                .delete("/api/v1/nodes/laptop")
                .with_ip(SERVING_IP)
                .json(json!({"offline": true, "force": true}))
                .await;
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            let body: Value = serde_json::from_str(&response.text()).unwrap();
            let id = body["data"]["id"].as_str().unwrap();
            let operation = finished(&state(&app).await, id).await;
            assert_eq!(operation["status"], "succeeded", "{operation}");
        } else {
            let response = app
                .delete(format!("/api/v1/nodes/{SERVING_NODE}/access/laptop"))
                .with_ip(SERVING_IP)
                .await;
            assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
        }
        // The route answers only once the bus cut the app off.
        assert!(refused(&laptop).await, "it is out, and stays out");
        assert!(refused(&live.dial(credentials)).await);
    }
}

/// Only the node at its own address, with the key the Hub recorded, gets a certificate. The answer is the documented one.
#[laravel::test(app = crate::app::testing)]
async fn a_node_is_certified_at_its_own_address_with_its_own_key(app: Application) {
    let s = state(&app).await;
    let key = NodeKey::generate().unwrap();
    for (name, address) in [("beast", "10.44.0.5"), ("other", "10.44.0.6")] {
        let now = Utc::now();
        db::insert_node(name, address, &[], now).await.unwrap();
        db::access::set_address(name, Some(address)).await.unwrap();
    }
    db::set_node_key("beast", &key.public()).await.unwrap();
    db::set_node_key("other", &NodeKey::generate().unwrap().public())
        .await
        .unwrap();
    // Somebody runs the bus.
    db::set_role("beast", "bus", "active", Utc::now())
        .await
        .unwrap();

    let own = rcgen::KeyPair::generate().unwrap().public_key_pem();
    let ask = async |key: &NodeKey, node: &str, at: i64, peer: [u8; 4]| {
        let request = Certify::sign(key, node, &own, at);
        let response = s
            .app
            .post("/api/v1/nodes/bus-certificate")
            .with_ip(peer)
            .json(serde_json::to_value(&request).unwrap())
            .await;
        (response.status(), response.json())
    };
    let (beast, other, now) = ([10, 44, 0, 5], [10, 44, 0, 6], Utc::now().timestamp());
    for (what, key, node, at, peer) in [
        ("another address", &key, "beast", now, other),
        ("another node's name", &key, "other", now, other),
        (
            "another key",
            &NodeKey::generate().unwrap(),
            "beast",
            now,
            beast,
        ),
        ("an old request", &key, "beast", now - 3600, beast),
        ("an unknown node", &key, "nobody", now, beast),
    ] {
        let (status, body) = ask(key, node, at, peer).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}: {body}");
        assert_eq!(body["error"]["code"], "node.certificate_refused", "{what}");
    }

    let (status, body) = ask(&key, "beast", now, beast).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["endpoints"], json!(["quic://10.44.0.5:4470"]));
    let openapi: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let documented = openapi["paths"]["/api/v1/nodes/bus-certificate"]["post"]["responses"]["200"]
        .pointer("/content/application~1json/schema/properties/data/required")
        .unwrap();
    for field in documented.as_array().unwrap() {
        assert!(!body["data"][field.as_str().unwrap()].is_null(), "{field}");
    }
    assert_eq!(
        body["data"].as_object().unwrap().len(),
        documented.as_array().unwrap().len()
    );
}

/// `process:logs` with `follow` opens one live log at the Process's node, and its lines reach the caller redacted. What the
/// node refuses is the answer of the request.
#[laravel::test(app = crate::app::testing)]
async fn a_followed_log_streams_from_its_node(app: Application) {
    let s: AppState = (*state(&app).await).clone();
    let live = LiveBus::start(&s).await;
    db::insert_node("beast", "10.44.0.5", &[], Utc::now())
        .await
        .unwrap();
    let id = orbit_hub_test_support::instance_on("beast", "shop", "laravel-app", "active").await;
    let key = NodeKey::generate().unwrap();
    let agent = live.enroll(&s, "beast", &key).await;
    db::record_seal_key("beast", "seal").await.unwrap();
    crate::presence::test_heartbeat("beast", Utc::now())
        .await
        .unwrap();
    let response = app
        .post("/api/v1/processes")
        .with_ip(SERVING_IP)
        .json(json!({"target_type": "instance", "target_id": id, "name": "queue", "runtime": "systemd",
            "command": ["php", "artisan", "queue:work"]}))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "{}",
        response.text()
    );
    let process = response.json()["data"]["input"]["process"]
        .as_i64()
        .unwrap();

    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let requests = Arc::clone(&asked);
    let _serving = agent
        .serve_logs(&fleet::to_node("beast", fleet::LOG), move |request, log| {
            let request: Value = serde_json::from_slice(&request.payload).unwrap();
            let first = requests.lock().unwrap().is_empty();
            requests.lock().unwrap().push(request);
            async move {
                if !first {
                    return Err(Refusal::new("log.source_failed", "https://u:pw@host failed"));
                }
                for frame in [
                    String::new(),
                    json!({"event": "log.lines", "data": {"lines": ["TOKEN=synthetic-private-value"]}})
                        .to_string(),
                    json!({"event": "log.ended", "data": {"reason": "source_ended"}}).to_string(),
                ] {
                    log.send(frame.into()).await.unwrap();
                }
                Ok(())
            }
        })
        .await
        .unwrap();
    let follow = || {
        app.get(format!(
            "/api/v1/processes/{process}/logs?follow=true&lines=5"
        ))
        .with_ip(SERVING_IP)
    };
    let response = follow().await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert_eq!(response.headers()["content-type"], "application/x-ndjson");
    let text = response.text();
    assert!(!text.contains("synthetic-private-value"), "{text}");
    let frames: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2, "{text}");
    assert_eq!(frames[1]["event"], "log.ended");
    let refused = follow().await;
    assert_eq!(
        refused.status(),
        StatusCode::BAD_GATEWAY,
        "{}",
        refused.text()
    );
    assert!(!refused.text().contains("u:pw"), "{}", refused.text());

    let asked = asked.lock().unwrap();
    assert_eq!(
        asked[0],
        json!({"lines": 5, "source": {
            "type": "process", "process_id": process, "name": "queue",
            "instance_id": id, "production": false,
        }})
    );
}
