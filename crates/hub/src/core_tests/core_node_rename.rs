//! A managed node gets another name while its agent works on a real message bus, and other nodes take its name and its address.
//! What it is does not change with either: its identity, credentials, grants, orders and connection stay its own.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::Utc;
use laravel::Application;
use laravel::testing::MakesHttpRequests;
use orbit_bus_client::Client;
use orbit_bus_client::client::Serving;
use orbit_bus_proto::{Id, fleet, order::Order};
use orbit_proto::{ActionResult, action};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::api::tests::{TestState, call, finished, instance_on, state};
use crate::bus::fake::Agent;
use crate::live_bus::{LiveBus, eventually, identity};
use crate::presence::Transport;
use crate::realtime::drain;
use crate::{AppState, access, bus_link, db, vpn};

const SECRET: &str = "synthetic-private-value";

/// Every identity that a hook was told to revoke.
static REVOKED: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Recorder;

impl access::AccessRemovalHook for Recorder {
    fn removed<'a>(&'a self, _: &'a str, _: &'a str) -> access::HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        _: &'a AppState,
        node: &'a str,
        change: access::Revocation<'a>,
    ) -> access::RevokeFuture<'a> {
        if matches!(change, access::Revocation::Identity) {
            REVOKED.lock().unwrap().push(node.to_owned());
        }
        Box::pin(std::future::ready(Ok(())))
    }
}

/// A Hub whose bus hears of every revocation, and which notes them.
fn app() -> Application {
    crate::app::testing_with(|state| {
        state.access_hooks = Arc::new(vec![Arc::new(bus_link::AccessRemoval), Arc::new(Recorder)]);
    })
}

async fn rename(s: &TestState, node: &str, new: &str) -> (StatusCode, Value) {
    let path = format!("/api/v1/nodes/{node}");
    call(s, Method::PATCH, &path, Some(json!({"name": new}))).await
}

/// An agent on the bus that notes the orders it carries out.
struct Fixture {
    client: Client,
    ran: Arc<Mutex<Vec<String>>>,
    /// An order ends once it gets one of these.
    leave: Arc<Semaphore>,
    /// Its orders fail, and say more than they should.
    fails: Arc<AtomicBool>,
    _serving: Serving,
}

impl Fixture {
    /// The agent of the new node `node` at `address`.
    async fn enroll(s: &TestState, bus: &LiveBus, node: &str, address: &str) -> Self {
        db::insert_node(node, node, &[], Utc::now()).await.unwrap();
        db::access::set_address(node, Some(address)).await.unwrap();
        // A macOS agent takes its WireGuard address from the operator.
        db::node_settings::set_platform(node, "macos")
            .await
            .unwrap();
        db::record_version(node, "0.1.0").await.unwrap();
        let client = bus.join(s, node).await;
        let hub = db::hub_key::signing_key().await.unwrap().verifying_key();
        let id = identity(node).await;
        let (ran, leave) = (
            Arc::<Mutex<Vec<String>>>::default(),
            Arc::new(Semaphore::new(0)),
        );
        let (runs, gate) = (Arc::clone(&ran), Arc::clone(&leave));
        let failing = Arc::<AtomicBool>::default();
        let fails = Arc::clone(&failing);
        let subject = fleet::to_node(&id, fleet::ORDER);
        let serving = client.serve_calls(&subject, move |request| {
            let order = Order::verify(
                &request.payload,
                hub.as_bytes(),
                &id,
                Utc::now().timestamp(),
            );
            let (runs, gate) = (Arc::clone(&runs), Arc::clone(&gate));
            let fails = Arc::clone(&fails);
            async move {
                let order = order?;
                runs.lock().unwrap().push(order.kind.clone());
                gate.acquire().await.unwrap().forget();
                let done = if fails.load(Ordering::SeqCst) {
                    ActionResult::failure(Uuid::nil(), format!("https://u:{SECRET}@host failed"))
                } else {
                    ActionResult::success(Uuid::nil(), json!({}))
                };
                Ok(serde_json::to_vec(&done).unwrap().into())
            }
        });
        Self {
            _serving: serving.await.unwrap(),
            client,
            ran,
            leave,
            fails: failing,
        }
    }

    fn ran(&self) -> usize {
        self.ran.lock().unwrap().len()
    }

    /// The connection it has, and how many it had before.
    fn connection(&self) -> (Option<Id>, u64) {
        let status = self.client.status().borrow().clone();
        (
            status.connected.map(|connected| connected.connection_id),
            status.reconnect_count,
        )
    }
}

/// Asks for a ping of `node`, and answers the Operation.
async fn ping(s: &TestState, node: &str) -> String {
    let path = format!("/api/v1/nodes/{node}/actions");
    let body = json!({"kind": action::PING, "params": {}});
    let (status, res) = call(s, Method::POST, &path, Some(body)).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    res["data"]["id"].as_str().unwrap().to_owned()
}

/// Has `node` carry out one order.
async fn works(s: &TestState, node: &str, agent: &Fixture) {
    let before = agent.ran();
    agent.leave.add_permits(1);
    let done = finished(s, &ping(s, node).await).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(done["node"], node);
    assert_eq!(agent.ran(), before + 1);
}

/// What the Hub answers the machine at `address`, which sends the same keyed request every time.
async fn keyed(app: &Application, address: [u8; 4]) -> (StatusCode, Value) {
    let response = app
        .request(Method::POST, "/api/v1/nodes/shared/actions")
        .with_ip(address)
        .header("idempotency-key", "same-key")
        .json(json!({"kind": action::PING, "params": {}}))
        .await;
    (response.status(), response.json())
}

async fn on_bus(s: &TestState, node: &str) {
    eventually(async || s.presence.transport(node) == Some(Transport::Bus)).await;
}

#[laravel::test(app = app)]
async fn a_renamed_node_shares_nothing_with_who_takes_its_name_and_its_address(app: Application) {
    let s = state(&app).await;
    let mut bus = LiveBus::serving(&s).await;
    db::insert_node("shared", "shared", &[], Utc::now())
        .await
        .unwrap();
    let first = Fixture::enroll(&s, &bus, "web", "10.44.0.31").await;
    let id = identity("web").await;
    db::access::add_grant("web", "shared", Utc::now())
        .await
        .unwrap();
    let (status, admitted) = keyed(&app, [10, 44, 0, 31]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{admitted}");
    finished(&s, admitted["data"]["id"].as_str().unwrap()).await;

    // An agent from before the identities moves first.
    db::node_wire::test_legacy("web", None).await;
    let (status, refused) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"]["code"], "node.identity_not_migrated");
    let node = db::node_ids::require("web").await.unwrap();
    db::node_wire::begin_cutover(node).await.unwrap();
    assert!(db::node_wire::finish_cutover(node, "web").await.unwrap());

    // Work that is under way keeps the name it was given, and ends once.
    let open = ping(&s, "web").await;
    eventually(async || first.ran() == 1).await;
    let (status, refused) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(refused["error"]["code"], "operation.target_busy");
    first.leave.add_permits(1);
    assert_eq!(finished(&s, &open).await["status"], "succeeded");
    assert_eq!(first.ran(), 1);

    let before = db::get_node("web").await.unwrap().unwrap();
    let connection = first.connection();
    REVOKED.lock().unwrap().clear();
    let (status, renamed) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["data"]["id"], id);
    assert_eq!(renamed["data"]["online"], true);
    works(&s, "edge", &first).await;
    bus_link::sync(&s).await.unwrap();
    assert_eq!(first.connection(), connection, "it never left the bus");
    assert!(REVOKED.lock().unwrap().is_empty());

    // Another address is another matter: who had it is cut off, and comes back as the same node.
    let moved = json!({"wireguard_ip": "10.44.0.32"});
    let (status, res) = call(&s, Method::PATCH, "/api/v1/nodes/edge", Some(moved)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(*REVOKED.lock().unwrap(), ["edge"]);
    eventually(async || first.connection().1 > connection.1).await;
    on_bus(&s, "edge").await;
    let after = db::get_node("edge").await.unwrap().unwrap();
    assert_eq!(after.id.to_string(), id);
    assert_eq!(after.nats_key, before.nats_key);
    assert_eq!(after.seal_key, before.seal_key);

    // Another node takes both.
    let second = Fixture::enroll(&s, &bus, "web", "10.44.0.31").await;
    let other = identity("web").await;
    assert_ne!(other, id);
    for round in 0..2 {
        let ran = (first.ran(), second.ran());
        works(&s, "web", &second).await;
        assert_eq!(first.ran(), ran.0, "an order of the other node");
        works(&s, "edge", &first).await;
        assert_eq!(second.ran(), ran.1 + 1, "an order of the other node");
        if round == 0 {
            // Both come back by themselves, each as itself.
            bus.stop().await;
            eventually(async || !s.presence.is_online("web") && !s.presence.is_online("edge"))
                .await;
            bus.start().await;
            on_bus(&s, "web").await;
            on_bus(&s, "edge").await;
        }
    }
    first.fails.store(true, Ordering::SeqCst);
    first.leave.add_permits(1);
    let failed = finished(&s, &ping(&s, "edge").await).await;
    assert_eq!(failed["status"], "failed");
    assert!(!failed.to_string().contains(SECRET), "{failed}");
    let edge = s.presence.connection("edge");
    drop(second);
    eventually(async || !s.presence.is_online("web")).await;
    assert_eq!(s.presence.connection("edge"), edge);

    // The grant and the key of the request stay with who had them.
    assert!(db::access::has_grant("edge", "shared").await.unwrap());
    assert!(!db::access::has_grant("web", "shared").await.unwrap());
    let (status, again) = keyed(&app, [10, 44, 0, 32]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{again}");
    assert_eq!(again["data"]["id"], admitted["data"]["id"]);
    let (status, stranger) = keyed(&app, [10, 44, 0, 31]).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{stranger}");
    db::access::add_grant("web", "shared", Utc::now())
        .await
        .unwrap();
    let (status, own) = keyed(&app, [10, 44, 0, 31]).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{own}");
    assert_ne!(own["data"]["id"], admitted["data"]["id"]);
    crate::api::tests::assert_operations_hold_none_of(&[SECRET]).await;
}

/// A log that somebody reads goes on over the bus under the node's new name.
#[laravel::test(app = app)]
async fn a_live_log_outlives_the_rename_of_its_node(app: Application) {
    use futures::StreamExt as _;
    let s = state(&app).await;
    let bus = LiveBus::serving(&s).await;
    let agent = Fixture::enroll(&s, &bus, "web", "10.44.0.31").await;
    let (say, said) = tokio::sync::watch::channel(0_u32);
    let subject = fleet::to_node(&identity("web").await, fleet::LOG);
    let serving = agent.client.serve_logs(&subject, move |_, log| {
        let mut said = said.clone();
        async move {
            let _ = log.send(String::new().into()).await;
            while said.changed().await.is_ok() {
                let line = said.borrow_and_update().to_string();
                let frame = json!({"event": "log.lines", "data": {"lines": [line]}});
                if log.send(frame.to_string().into()).await.is_err() {
                    break;
                }
            }
            Ok(())
        }
    });
    let _serving = serving.await.unwrap();
    let log = orbit_hub_core::logs::follow(&s, "web", json!({}), 5, Vec::new(), "logs_failed");
    let mut log = log.await.unwrap().into_body().into_data_stream();
    let mut next = async |n: u32| {
        say.send_replace(n);
        let line = tokio::time::timeout(Duration::from_secs(20), log.next()).await;
        let line: Value = serde_json::from_slice(&line.unwrap().unwrap().unwrap()).unwrap();
        assert_eq!(line["data"]["lines"], json!([n.to_string()]), "{line}");
    };
    next(1).await;
    let (status, res) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    next(2).await;
}

/// Each row of every table, as SQL writes its values.
async fn records() -> std::collections::BTreeMap<String, Vec<String>> {
    let read = async |query: String| -> Vec<String> {
        let rows = laravel::db::default_connection()
            .unwrap()
            .query(&*Box::leak(query.into_boxed_str()))
            .select()
            .await
            .unwrap();
        rows.iter().map(|row| row.try_get(0).unwrap()).collect()
    };
    let tables = "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'";
    let mut all = std::collections::BTreeMap::new();
    for table in read(tables.into()).await {
        // Who asked for what: the request itself is one more.
        if table == "activities" || table == "activity_log" {
            continue;
        }
        let columns = read(format!("SELECT name FROM pragma_table_info('{table}')")).await;
        let row: Vec<String> = columns
            .iter()
            .map(|column| format!("'{column}=' || quote(\"{column}\")"))
            .collect();
        let rows = format!("SELECT {} FROM \"{table}\"", row.join(" || ' ' || "));
        all.insert(table, read(rows).await);
    }
    all
}

#[laravel::test(app = crate::app::testing)]
async fn a_rename_writes_the_name_and_nothing_else(app: Application) {
    let s = state(&app).await;
    let now = Utc::now();
    db::insert_node("web", "web", &[], now).await.unwrap();
    let instance = instance_on("web", "shop", "laravel-app", "active").await;
    db::insert_node("worker", "worker", &[], now).await.unwrap();
    let id = db::node_ids::require("web").await.unwrap().to_string();
    for role in ["app-prod", "ingress"] {
        db::set_role("web", role, "active", now).await.unwrap();
    }
    db::access::set_address("web", Some("10.44.0.31"))
        .await
        .unwrap();
    db::access::add_grant("web", "worker", now).await.unwrap();
    db::access::add_grant("worker", "web", now).await.unwrap();
    db::sql("UPDATE instances SET worker_node = (SELECT id FROM nodes WHERE name = 'web')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let mut op = crate::operations::record("web", "node.action", json!({"node": "web"}))
        .await
        .unwrap();
    crate::operations::conclude(&mut op, Ok(json!({})));
    db::finish_operation(&op).await.unwrap();
    let fields = db::clusters::Fields {
        name: "Lab".into(),
        tld: None,
    };
    let cluster = db::clusters::insert(&fields, now).await.unwrap();
    db::clusters::add_member(cluster, "web", now).await.unwrap();
    for statement in [
        "INSERT INTO github_node_grants (node, can_write_github, updated_at) VALUES (?1, 1, ?2)",
        "INSERT INTO processes (node, name, runtime, spec, desired_state, status, created_at, updated_at)
         VALUES (?1, 'worker', 'systemd', '{}', 'running', 'active', ?2, ?2)",
        "INSERT INTO routes (node, domain, publication, status, created_at, updated_at)
         VALUES (?1, 'site.example', 'private', 'active', ?2, ?2)",
        "INSERT INTO instance_replicas (project_id, destination, source_id, source, cluster_id, enabled,
             intended_version, revision, operation_id)
         SELECT project_id, ?1, id, ?1, (SELECT id FROM clusters), 1, ?2, 1, (SELECT id FROM operations) FROM instances",
    ] {
        db::sql(statement)
            .unwrap()
            .bind(&id)
            .bind(db::ts(now))
            .statement()
            .await
            .unwrap();
    }
    crate::presence::test_heartbeat("web", now).await.unwrap();
    let (before, connection) = (records().await, s.presence.connection("web"));
    for table in [
        "nodes",
        "node_roles",
        "node_access",
        "instances",
        "github_node_grants",
        "cluster_nodes",
        "instance_replicas",
        "operations",
        "processes",
        "routes",
    ] {
        assert!(
            before[table].iter().any(|row| row.contains(&id)),
            "{table} holds the node: {:?}",
            before[table]
        );
    }

    let (status, res) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let after = records().await;
    for (table, rows) in &before {
        if table == "nodes" {
            let renamed: Vec<_> = rows
                .iter()
                .map(|row| row.replace(" name='web'", " name='edge'"))
                .collect();
            assert_eq!(after[table], renamed);
        } else {
            assert_eq!(&after[table], rows, "{table}");
        }
    }
    let shown = db::instances::get(instance).await.unwrap().unwrap();
    assert_eq!(shown.worker_node.as_deref(), Some("edge"));
    assert_eq!(s.presence.connection("edge"), connection);
}

fn vpn_agent() -> Application {
    crate::app::testing_with(|state| {
        let agent = Agent::new(|kind, params| match kind {
            action::VPN_CONVERGE => Ok(json!({
                "wireguard": {"public_key": "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="},
                "dns": {"digest": orbit_hub_core::vpn_zone::expected_digest(kind, params).unwrap_or_default()}
            })),
            _ => Ok(json!({})),
        });
        let bus = crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix);
        state.bus = Arc::new(bus.with_agent(agent));
    })
}

/// The private DNS and every subscriber hear of a rename that was saved, at once and under the new name alone, and nothing of one
/// that was not.
#[laravel::test(app = vpn_agent)]
async fn only_a_saved_rename_reaches_the_dns_and_the_clients(app: Application) {
    let s = state(&app).await;
    let agent = Arc::clone(s.bus.agent().unwrap());
    let now = Utc::now();
    for (node, address) in [
        ("vpn", "10.44.0.1"),
        ("web", "10.44.0.31"),
        ("sibling", "10.44.0.33"),
    ] {
        db::insert_node(node, node, &[], now).await.unwrap();
        db::access::set_address(node, Some(address)).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
    }
    for role in ["vpn", "dns"] {
        db::set_role("vpn", role, "active", now).await.unwrap();
    }
    for node in ["web", "sibling"] {
        db::set_role(node, "app-prod", "active", now).await.unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    let body = json!({"address": "10.44.0.1/24"});
    let (status, res) = call(&s, Method::PATCH, "/api/v1/vpn", Some(body)).await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let (_, res) = call(&s, Method::POST, "/api/v1/vpn/converge", None).await;
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let zone = || {
        let sent = agent
            .runs()
            .into_iter()
            .rfind(|run| run.kind == action::VPN_CONVERGE);
        sent.unwrap().params["dns"].clone()
    };
    let domain = db::vpn::settings().await.unwrap().unwrap().domain;
    let names = |zone: &Value, node: &str| {
        let record = zone["records"][format!("{node}.{domain}")].clone();
        (record, zone["suffixes"][node].clone())
    };
    let (at, sibling) = (json!("10.44.0.31"), json!("10.44.0.33"));
    assert_eq!(names(&zone(), "web").1, at, "{}", zone());

    drain(&s, |_, _| std::future::ready(true)).await;
    let (orders, operations) = (
        agent.runs().len(),
        crate::api::tests::operation_count().await,
    );
    // One is refused before the transaction, and one ends within it, after the name was written.
    let (status, res) = rename(&s, "web", "Sibling").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
    db::sql(
        "CREATE TRIGGER refuses AFTER UPDATE OF name ON nodes BEGIN SELECT RAISE(ABORT, 'the disk is full'); END",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let (status, res) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{res}");
    db::sql("DROP TRIGGER refuses")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(db::get_node("web").await.unwrap().is_some());
    assert!(s.presence.is_online("web"));
    assert!(s.presence.last_agent("edge").is_none());
    let mut events = Vec::new();
    drain(&s, |subject, payload| {
        events.push((subject, serde_json::from_slice::<Value>(&payload).unwrap()));
        std::future::ready(true)
    })
    .await;
    assert!(
        events
            .iter()
            .all(|(subject, _)| subject == "orbit.events.activity.created"),
        "{events:?}"
    );
    assert_eq!(agent.runs().len(), orders);
    assert_eq!(crate::api::tests::operation_count().await, operations);

    agent.renamed("web", "edge");
    let (status, res) = rename(&s, "web", "edge").await;
    assert_eq!(status, StatusCode::OK, "{res}");
    let filter = db::OperationFilter {
        node: Some("vpn"),
        kind: Some(vpn::KIND),
        status: None,
        before: None,
    };
    let push = db::list_operations(&filter, 1).await.unwrap();
    let push = finished(&s, &push[0].1.id.to_string()).await;
    assert_eq!(push["status"], "succeeded", "{push}");
    let zone = zone();
    assert_eq!(names(&zone, "edge").1, at, "{zone}");
    assert_eq!(names(&zone, "web"), (Value::Null, Value::Null), "{zone}");
    assert_eq!(names(&zone, "sibling").1, sibling);

    events.clear();
    drain(&s, |subject, payload| {
        events.push((subject, serde_json::from_slice(&payload).unwrap()));
        std::future::ready(true)
    })
    .await;
    let nodes: Vec<_> = events
        .iter()
        .filter(|(subject, _)| subject.starts_with("orbit.events.node."))
        .collect();
    assert_eq!(nodes[0].0, "orbit.events.node.deleted");
    assert_eq!(nodes[0].1["data"], json!({"name": "web"}));
    assert_eq!(nodes[1].0, "orbit.events.node.updated");
    assert_eq!(nodes[1].1["id"], "edge");
    assert_eq!(nodes[1].1["data"]["online"], true, "{:?}", nodes[1].1);
}
