use std::{
    collections::BTreeSet,
    net::Ipv4Addr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, Method, StatusCode, header},
    routing::{get, put},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use laravel::{Application, crypt::Encrypted, testing::TestResponse};
use orbit_ext_metrics::dashboard::{Ask, query};
use orbit_extension::{Caller, Host, OperationStatus};
use orbit_proto::{action, dashboard, rpc};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

use crate::{
    AppState,
    api::tests::{HubRequests, SERVING_IP, SERVING_NODE, assert_operations_hold_none_of, state},
    bus::{Bus, fake::Agent},
    db,
    private_https::serve_https_with_certificate_pending,
};

#[path = "metrics_databases.rs"]
mod databases;
#[path = "metrics_processes.rs"]
mod processes;
#[path = "metrics_routes.rs"]
mod routes;
#[path = "metrics_runs.rs"]
mod runs;

const NODE: &str = "services";
const NODE_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 9);
const METRICS: &str = "/api/v1/metrics";
const DISCOVERY: &str = "/api/v1/metrics/discovery";
const TASK_INSIGHTS: &str = "/api/v1/metrics/task-insights";
const COUNTERS: &str = "/api/v1/metrics/counters";
const BUS: &str = "/api/v1/metrics/bus";
const CREDENTIALS: &str = "/api/v1/metrics/credentials";
const RESET: &str = "/api/v1/metrics/credentials/reset";
const AUTHORIZE: &str = "/api/v1/metrics/grafana/authorize";
const METRICS_STATUS: &str = "/api/v1/metrics/status";
const EXPORTER: &str = "app-dev";
const EXPORTER_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 11);
const EXPORTERS: &str = "/api/v1/metrics/exporters/app-dev";
const METRICS_TEXT: &str = "# TYPE web_requests_total counter\nweb_requests_total 2\n";
const PEER_HEADER: &str = orbit_extension::FORWARDED_PEER_HEADER;

struct Grafana {
    login: Arc<Mutex<String>>,
    server: JoinHandle<()>,
}

impl Grafana {
    async fn start(app: &Application, certificate_pending: bool) -> Self {
        let cert = rcgen::generate_simple_self_signed(vec!["metrics.orbit".to_owned()]).unwrap();
        let config = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.cert.der().clone()],
                PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
            )
            .unwrap();
        db::pki::put_root(
            &cert.cert.pem(),
            db::encrypt(cert.signing_key.serialize_pem()).await.unwrap(),
            "generated",
            false,
        )
        .await
        .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        state(app)
            .await
            .test_private_route_destination
            .set(listener.local_addr().unwrap())
            .unwrap();
        let login = Arc::new(Mutex::new("admin".to_owned()));
        let router = Router::new()
            .route("/api/user", get(Self::verify))
            .route("/api/user/password", put(Self::change))
            .with_state(Arc::clone(&login));
        let server = serve_https_with_certificate_pending(
            listener,
            TlsAcceptor::from(Arc::new(config)),
            router,
            certificate_pending,
        );
        Self { login, server }
    }

    fn authenticated(headers: &HeaderMap, password: &str) -> bool {
        let basic = STANDARD.encode(format!("admin:{password}"));
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            == Some(&format!("Basic {basic}"))
    }

    async fn verify(State(login): State<Arc<Mutex<String>>>, headers: HeaderMap) -> StatusCode {
        if Self::authenticated(&headers, &login.lock().unwrap()) {
            StatusCode::OK
        } else {
            StatusCode::UNAUTHORIZED
        }
    }

    async fn change(
        State(login): State<Arc<Mutex<String>>>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> StatusCode {
        let mut login = login.lock().unwrap();
        if !Self::authenticated(&headers, &login) {
            return StatusCode::UNAUTHORIZED;
        }
        let Some(next) = body["newPassword"].as_str() else {
            return StatusCode::BAD_REQUEST;
        };
        if body["oldPassword"] != *login || body["confirmNew"] != next || next == *login {
            return StatusCode::BAD_REQUEST;
        }
        *login = next.to_owned();
        StatusCode::OK
    }

    fn password(&self) -> String {
        self.login.lock().unwrap().clone()
    }
}

impl Drop for Grafana {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn testing() -> Application {
    let builder = crate::app::testing_builder(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let agent = Agent::new(|kind, params| match kind {
            action::PROCESS_CREATE => Ok(json!({"state": "running"})),
            action::PROCESS_STOP => Ok(json!({"state": "exited"})),
            rpc::kind::METRICS_DASHBOARD => counted(params),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });
    crate::app::testing_mcp_from(builder.with_services(|services| {
        services.instance(orbit_hub_core::testing::SnapshotFixture::default());
    }))
}

async fn tool(app: &Application, name: &str, arguments: Value) -> Value {
    let response = app
        .post("/mcp")
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}
        }))
        .await;
    response.assert_ok();
    let result = response.json();
    serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

/// How much the stub agent counts for a resource in each hour: another number for each.
fn pace(scope: dashboard::Scope) -> f64 {
    match scope {
        dashboard::Scope::Project { id } => id as f64 + 0.25,
        dashboard::Scope::Node { id } => f64::from(id.as_fields().0) + 0.5,
        dashboard::Scope::Granted => 0.75,
    }
}

/// The stub agent's answer to a Dashboard question. Over a week it has more to say than was asked, and over a month it fails.
fn counted(params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let query: dashboard::Query = serde_json::from_value(params.clone()).unwrap();
    let mut reply = dashboard::Reply::build(&query, None, |_, _, _| {
        dashboard::Count::new(Some(pace(query.scope)), BTreeSet::new())
    });
    match query.period {
        dashboard::Period::Day => {}
        dashboard::Period::Week => {
            let buckets = reply.series[0].buckets.clone();
            reply.series[0].buckets.extend(buckets);
        }
        dashboard::Period::Month => {
            return Err(orbit_proto::ActionError::coded(
                "rpc.unknown",
                "synthetic-hunter2",
            ));
        }
    }
    Ok(serde_json::to_value(reply).unwrap())
}

async fn identity(node: &str) -> uuid::Uuid {
    let id = db::node_ids::require(node).await.unwrap();
    id.to_string().parse().unwrap()
}

async fn node_caller(node: &str) -> Caller {
    Caller::Node {
        id: identity(node).await.to_string(),
        name: node.into(),
    }
}

fn ask(scope: Option<dashboard::Scope>, period: &str) -> Ask {
    Ask {
        scope,
        end: Utc::now(),
        period: period.into(),
    }
}

/// A Dashboard question reaches only the node Metrics is placed on, only about one resource its caller has access to, and
/// brings back only what that resource counted.
async fn assert_dashboard_stays_in_scope(app: &Application) {
    use dashboard::{Metric, Omission, Reach, Reason, Reply, Scope};

    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    let host = app.resolve::<dyn Host>().await;
    for (id, node) in [(42, EXPORTER), (43, NODE)] {
        db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, node, created_at, updated_at)
                 VALUES (?1, 'P' || ?1, 'p' || ?1, 'p' || ?1, 'laravel', 'public', (SELECT id FROM nodes WHERE name = ?2), ?3, ?3)",
        )
        .unwrap()
        .bind(id)
        .bind(node)
        .bind(db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    }
    let hub = node_caller(SERVING_NODE).await;
    let exporter = node_caller(EXPORTER).await;
    let (own, other) = (
        Scope::Node {
            id: identity(EXPORTER).await,
        },
        Scope::Node {
            id: identity(NODE).await,
        },
    );
    let (project, foreign) = (Scope::Project { id: 42 }, Scope::Project { id: 43 });
    let asked = || {
        let runs = agent.runs().into_iter();
        let runs = runs.filter(|run| run.kind == rpc::kind::METRICS_DASHBOARD);
        runs.collect::<Vec<_>>()
    };
    let refused = async |caller: &Caller, ask: Ask| {
        let error = query(&*host, caller, ask).await.unwrap_err();
        (error.status, error.code)
    };

    // Nothing of these reaches the agent.
    let invalid = (422, "validation.failed");
    assert_eq!(refused(&hub, ask(None, "24h")).await, invalid);
    for period in ["", "1h", "24H", "24h]) or vector(1"] {
        assert_eq!(refused(&hub, ask(Some(project), period)).await, invalid);
    }
    let future = Ask {
        end: Utc::now() + chrono::Duration::minutes(5),
        ..ask(Some(project), "24h")
    };
    assert_eq!(refused(&hub, future).await, invalid);
    let denied = (403, "metrics.scope_required");
    for (caller, scope) in [
        (&exporter, foreign),
        (&exporter, other),
        (&Caller::Unidentified, project),
        (&hub, Scope::Project { id: 44 }),
        (
            &hub,
            Scope::Node {
                id: uuid::Uuid::from_u128(7),
            },
        ),
    ] {
        assert_eq!(refused(caller, ask(Some(scope), "24h")).await, denied);
    }
    let role = async |status: &str| {
        db::set_role(NODE, "app-prod", status, Utc::now())
            .await
            .unwrap()
    };
    role("failed").await;
    let unfit = (409, "metrics.node_unavailable");
    assert_eq!(refused(&hub, ask(Some(project), "24h")).await, unfit);
    role("active").await;
    assert_eq!(asked().len(), 0);

    let epoch = db::counters::epoch().await.unwrap();
    // Each resource gets its own numbers, as the agent computed them, and the question names nothing else.
    let mut replies = Vec::new();
    for (caller, scope) in [
        (&exporter, project),
        (&exporter, own),
        (&hub, project),
        (&hub, foreign),
        (&hub, other),
    ] {
        let reply = query(&*host, caller, ask(Some(scope), "24h"))
            .await
            .unwrap();
        assert_eq!((reply.scope, reply.series[0].buckets.len()), (scope, 24));
        let numbers = reply.series.iter().flat_map(|one| &one.buckets);
        for bucket in numbers.filter(|bucket| !bucket.partial) {
            assert_eq!(bucket.count.value, Some(pace(scope)), "{scope:?}");
        }
        assert!(reply.series.iter().all(|one| one.change.is_some()));
        replies.push(reply);
    }
    let sent = asked();
    assert!(sent.iter().all(|run| run.node == NODE), "{sent:?}");
    let scopes: Vec<_> = sent.iter().map(|run| run.params["scope"].clone()).collect();
    let expected = [project, own, project, foreign, other];
    assert_eq!(json!(scopes), json!(expected));
    for run in &sent {
        let mut keys: Vec<_> = run.params.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["end", "epoch", "period", "reach", "scope"]);
        assert_eq!(run.params["epoch"], json!(epoch));
    }

    // One resource reaches itself only, also for a caller with access to the whole fleet.
    let reach =
        |params: &Value| -> Reach { serde_json::from_value(params["reach"].clone()).unwrap() };
    for (run, scope) in sent.iter().zip(expected) {
        let reach = reach(&run.params);
        let machines: Vec<_> = reach.machines.iter().map(|one| one.id).collect();
        let (projects, nodes) = match scope {
            Scope::Project { id } => (vec![id], vec![]),
            Scope::Node { id } => (vec![], vec![id]),
            Scope::Granted => unreachable!(),
        };
        assert_eq!(
            (reach.fleet, reach.projects, machines),
            (false, projects, nodes)
        );
    }

    // All that a caller has access to is the fleet with Hub access. Otherwise it is its own node, those it has a grant to and
    // the Projects on them, without any total that others are in.
    let granted = async |caller: &Caller| {
        let ask = ask(Some(Scope::Granted), "24h");
        let reply = query(&*host, caller, ask).await.unwrap();
        (reply, reach(&asked().pop().unwrap().params))
    };
    let (reply, all) = granted(&hub).await;
    assert!(all.fleet);
    let ids: Vec<_> = all.machines.iter().map(|one| one.id).collect();
    for node in [SERVING_NODE, EXPORTER, NODE] {
        assert!(ids.contains(&identity(node).await), "{node}");
    }
    let shown = |reply: &Reply, metric| reply.series.iter().any(|one| one.metric == metric);
    let fleet_only = [
        Metric::OperationSeconds,
        Metric::Tokens,
        Metric::UnattributedTokens,
    ];
    assert!(fleet_only.iter().all(|&metric| shown(&reply, metric)));
    assert_eq!(reply.omitted, []);
    let limited = async |projects: &[i64], nodes: &[&str]| {
        let (reply, reach) = granted(&exporter).await;
        let mut expected = Vec::new();
        for node in nodes {
            expected.push(identity(node).await);
        }
        let mut machines: Vec<_> = reach.machines.iter().map(|one| one.id).collect();
        expected.sort();
        machines.sort();
        assert_eq!((reach.fleet, &*reach.projects), (false, projects));
        assert_eq!(machines, expected);
        assert_eq!(reply.machines.len(), nodes.len());
        assert!(!fleet_only.iter().any(|&metric| shown(&reply, metric)));
        assert_eq!(
            reply.omitted,
            [
                Omission::MultiNodeOperations,
                Omission::OperationSeconds,
                Omission::Tokens
            ]
        );
    };
    limited(&[42], &[EXPORTER]).await;
    db::access::add_grant(EXPORTER, NODE, Utc::now())
        .await
        .unwrap();
    limited(&[42, 43], &[EXPORTER, NODE]).await;
    db::access::remove_grant(EXPORTER, NODE).await.unwrap();
    limited(&[42], &[EXPORTER]).await;
    let nobody = ask(Some(Scope::Granted), "24h");
    assert_eq!(refused(&Caller::Unidentified, nobody).await, denied);
    let sent = asked();

    // Asking again, also when the agent was away for a moment, only reads.
    let before = (agent.runs().len(), operation_count().await);
    agent.fail_next_calls_with_no_responders(1);
    let again = Ask {
        scope: Some(project),
        end: replies[0].current.end,
        period: "24h".into(),
    };
    for _ in 0..2 {
        let reply = query(&*host, &exporter, again.clone()).await.unwrap();
        assert_eq!(reply, replies[0]);
    }
    assert_eq!(
        (agent.runs().len(), asked().len()),
        (before.0 + 2, sent.len() + 2)
    );
    assert_eq!(operation_count().await, before.1);

    // Too long, failed or late: every bucket is there, and says that nothing is known.
    let late = AppState {
        bus: Arc::new(
            Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(Arc::clone(agent))
                .with_call_delay(Duration::from_mins(1)),
        ),
        ..(*state).clone()
    };
    let github = (*app.resolve::<orbit_github_api::GitHubApi>().await).clone();
    let late = crate::extension_host::host(Arc::new(late), github);
    let late: &dyn Host = &late;
    for (host, period, reason) in [
        (&*host, "7d", Reason::TooLarge),
        (&*host, "30d", Reason::Unavailable),
        (late, "24h", Reason::TimedOut),
    ] {
        let reply = query(host, &hub, ask(Some(project), period)).await.unwrap();
        let asked = dashboard::Query {
            scope: project,
            epoch,
            reach: Reach {
                projects: vec![42],
                ..Reach::default()
            },
            end: reply.current.end,
            period: reply.period,
        };
        assert_eq!(reply, Reply::gap(&asked, reason));
        assert!(reply.series.iter().all(|one| one.current.value.is_none()));
    }

    // Another node takes the name. It is another resource, and has no access to the one that had the name before.
    db::sql("UPDATE nodes SET name = 'moved' WHERE name = ?1")
        .unwrap()
        .bind(EXPORTER)
        .statement()
        .await
        .unwrap();
    seed_node(app, EXPORTER, Ipv4Addr::new(10, 44, 0, 12)).await;
    let successor = node_caller(EXPORTER).await;
    assert_eq!(refused(&successor, ask(Some(own), "24h")).await, denied);
    let moved = node_caller("moved").await;
    let successor_scope = Scope::Node {
        id: identity(EXPORTER).await,
    };
    // Who asked before the rename is still the node that moved, whatever its name says by now.
    db::sql("UPDATE projects SET node = ?1 WHERE id = 43")
        .unwrap()
        .bind(identity(EXPORTER).await.to_string())
        .statement()
        .await
        .unwrap();
    let count = asked().len();
    for scope in [successor_scope, foreign] {
        assert_eq!(refused(&exporter, ask(Some(scope), "24h")).await, denied);
        query(&*host, &successor, ask(Some(scope), "24h"))
            .await
            .unwrap();
    }
    for scope in [own, project] {
        query(&*host, &exporter, ask(Some(scope), "24h"))
            .await
            .unwrap();
    }
    assert_eq!(asked().len(), count + 4);
    // A caller whose node is gone is nobody.
    let gone = Caller::Node {
        id: uuid::Uuid::from_u128(4).to_string(),
        name: SERVING_NODE.into(),
    };
    assert_eq!(refused(&gone, ask(Some(project), "24h")).await, denied);

    // A restore starts another epoch and turns the Project numbers back. The agent hears of the new one only, and finds nothing
    // that an earlier Project with the number counted.
    let (rotate, _) = db::counters::ROTATE.split_once(';').unwrap();
    let rotated = db::sql(rotate).unwrap().update().await.unwrap();
    assert_eq!(rotated, 1);
    query(&*host, &hub, ask(Some(project), "24h"))
        .await
        .unwrap();
    let restored = db::counters::epoch().await.unwrap();
    assert_ne!(restored, epoch);
    assert_eq!(asked().pop().unwrap().params["epoch"], json!(restored));
    // The exporters name a machine by its name and address, and each of the two goes with its own.
    let address = db::get_node("moved").await.unwrap().unwrap().wireguard_ip;
    for (caller, scope, name, address) in [
        (
            &successor,
            successor_scope,
            EXPORTER,
            Some("10.44.0.12".to_owned()),
        ),
        (&moved, own, "moved", address),
    ] {
        query(&*host, caller, ask(Some(scope), "24h"))
            .await
            .unwrap();
        let last = asked().pop().unwrap();
        assert_eq!(last.params["scope"], json!(scope));
        let Scope::Node { id } = scope else {
            unreachable!()
        };
        let [machine] = &*reach(&last.params).machines else {
            panic!("{last:?}")
        };
        assert_eq!((machine.id, &*machine.name), (id, name));
        assert_eq!(machine.address.map(|ip| ip.to_string()), address);
    }
}

/// The Dashboard read has one time and one scope for all of its sources, and one that is late takes nothing from the others. What
/// it asks for stays the same however much there is.
async fn assert_dashboard_keeps_what_a_late_source_leaves(app: &Application) {
    use orbit_hub_core::testing::SnapshotFixture;

    const EMAIL: &str = "synthetic-owner@example.test";
    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    let host = app.resolve::<dyn Host>().await;
    let caller = async |node: &str| {
        let ip = db::get_node(node).await.unwrap().unwrap().wireguard_ip;
        let ip = ip.unwrap().parse().unwrap();
        crate::access::caller(ip).await.unwrap().unwrap()
    };
    let hub = caller(SERVING_NODE).await;
    let now: chrono::DateTime<Utc> = "2026-12-30T10:42:05.250Z".parse().unwrap();
    let show = async |state: &AppState, host: &dyn Host, caller: &crate::access::Caller| {
        let period = dashboard::Period::Day;
        let read = crate::api::insights::read(state, host, caller, period, now);
        let shown = serde_json::to_value(read.await.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };

    // What is off is a gap of its own, and its numbers are not zero.
    let off = show(&state, &*host, &hub).await;
    let gap =
        |reason: &str| json!({"status": "unavailable", "reason": reason, "observed_at": null});
    for source in ["visitors", "ai_limits", "blockers", "cancelled_tasks"] {
        assert_eq!(off["sources"][source], gap("disabled"), "{source}");
    }
    assert_eq!(off["sites"], Value::Null);
    assert_eq!(off["now"]["blockers"], Value::Null);
    assert_eq!(off["now"]["ai_limits"], Value::Null);
    assert_eq!(off["items"]["cancelled_tasks"], Value::Null);
    assert_eq!(off["sources"]["metrics"]["status"], "partial");

    for slug in ["ai-router", "tasks"] {
        let path = format!("/api/v1/extensions/{slug}/enable");
        app.post(&path).await.assert_ok();
    }
    let unset = show(&state, &*host, &hub).await;
    assert_eq!(unset["sources"]["ai_limits"], gap("not_configured"));
    db::sql(
        "INSERT INTO ai_router_setups (id, router_url, management_key, created_at, updated_at)
         VALUES (1, 'http://127.0.0.1:1', ?1, '', '')",
    )
    .unwrap()
    .bind(db::encrypt("synthetic-hunter2".to_owned()).await.unwrap())
    .statement()
    .await
    .unwrap();
    let windows = |used: f64, resets: &str| {
        json!([
            {"label": "5h", "used_percent": used, "remaining_percent": 100.0 - used, "resets_at": resets},
            {"label": "7d", "used_percent": 99.0, "remaining_percent": 1.0, "resets_at": "2026-12-30T10:00:00Z"},
        ])
    };
    let account = |id: &str, windows: Value| {
        json!({"id": id, "auth_file": "synthetic.json", "provider": "claude", "label": EMAIL, "disabled": false,
            "status": "enabled", "windows": windows, "success": 1, "failed": 0})
    };
    let accounts = json!([
        account("a", windows(20.0, "2026-12-30T12:00:00Z")),
        account("b", windows(40.0, "2026-12-30T11:00:00Z")),
        account("c", json!([])),
    ]);
    let fixture = app.resolve::<SnapshotFixture>().await;
    *fixture.0.lock().unwrap() = Some(
        serde_json::to_vec(&json!({
            "collected_at": "2026-12-30T10:40:00Z", "accounts": accounts, "models": [], "offered": {},
            "providers": [{"provider": "claude", "accounts": accounts, "windows": []}],
        }))
        .unwrap(),
    );
    let mut report =
        json!({"node": NODE, "observed_at": now, "roles": {}, "tools": {}, "settings": ""});
    report["reboot_required"] = json!(true);
    let reported = serde_json::from_value(report).unwrap();
    assert!(state.node_states.record(reported, now));

    let full = show(&state, &*host, &hub).await;
    assert_eq!(full["scope"], "fleet");
    // One time for everything, in whole seconds.
    assert_eq!(full["end"], "2026-12-30T10:42:05Z");
    assert_eq!(full["start"], "2026-12-29T11:00:00Z");
    assert_eq!(
        full["previous"],
        json!({"start": "2026-12-28T11:00:00Z", "end": "2026-12-29T10:42:05Z"})
    );
    assert_eq!(
        json!([full["step_seconds"], full["buckets"], full["last_partial"]]),
        json!([3600, 24, true])
    );
    let runs = agent.runs();
    let asked = runs
        .iter()
        .rev()
        .find(|run| run.kind == rpc::kind::METRICS_DASHBOARD);
    assert_eq!(asked.unwrap().params["end"], full["end"]);
    let series = |body: &Value, metric: &str, group: &str| {
        let all = body["series"].as_array().unwrap().iter();
        let mut own = all.filter(|one| one["metric"] == metric && one["group"] == group);
        own.next().unwrap_or(&Value::Null).clone()
    };
    let failed = series(&full, "operations", "failed");
    for (window, total) in [("current", 18.0), ("previous", 18.0)] {
        let window = &failed[window];
        assert_eq!(window["values"], json!(vec![0.75; 24]));
        assert_eq!(window["value"], total);
        assert_eq!(window["coverage"], "complete");
        assert_eq!(window["incomplete"], json!([]));
    }
    assert_eq!(failed["estimated"], true);

    // The limits that still hold, with how many accounts report them, and no account.
    let limits = json!([{
        "ref": {"type": "ai_provider", "id": "claude"}, "name": "Claude", "active_accounts": 3, "disabled_accounts": 0,
        "windows": [{"id": "5h", "used_percent": 30.0, "resets_at": "2026-12-30T11:00:00Z", "covered_accounts": 2, "total_accounts": 3}],
        "path": "/api/v1/ai-router/providers/claude",
    }]);
    assert_eq!(full["now"]["ai_limits"], limits);
    assert_eq!(
        full["sources"]["ai_limits"],
        json!({"status": "partial", "reason": null, "observed_at": "2026-12-30T10:40:00Z"})
    );
    let restarts = full["now"]["restarts"].as_array().unwrap();
    let restart = |name: &str| restarts.iter().find(|one| one["name"] == name).unwrap();
    assert_eq!(restart(NODE)["required"], true);
    assert_eq!(
        restart(EXPORTER)["required"],
        Value::Null,
        "no report is no answer"
    );
    assert_eq!(full["sources"]["restarts"]["status"], "partial");
    assert_eq!(full["sources"]["blockers"]["status"], "available");
    assert_eq!(full["now"]["blockers"]["count"], 0);

    // Metrics answers too late. Its series are there as gaps, and all else is as before.
    let slow = Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(Arc::clone(agent));
    let late = AppState {
        bus: Arc::new(slow.with_call_delay(Duration::from_mins(1))),
        ..(*state).clone()
    };
    let github = (*app.resolve::<orbit_github_api::GitHubApi>().await).clone();
    let late_host = crate::extension_host::host(Arc::new(late), github);
    let left = show(&state, &late_host, &hub).await;
    assert_eq!(left["sources"]["metrics"], gap("timed_out"));
    let failed = series(&left, "operations", "failed");
    assert_eq!(failed["current"]["values"], json!(vec![Value::Null; 24]));
    assert_eq!(failed["current"]["value"], Value::Null);
    assert_eq!(
        failed["current"]["incomplete"],
        json!([{"first": 0, "last": 23, "coverage": "gap", "reasons": ["timed_out"]}])
    );
    assert_eq!(left["now"]["ai_limits"], limits);
    for part in ["ai_limits", "restarts", "blockers", "failed_operations"] {
        assert_eq!(left["sources"][part], full["sources"][part], "{part}");
    }
    assert_eq!(left["now"]["restarts"], full["now"]["restarts"]);

    // However many tasks and Operations there are, the node is asked once, and the database as often as before.
    let statements = Arc::new(AtomicUsize::new(0));
    let counting = Arc::clone(&statements);
    laravel::db::listen(move |_| {
        counting.fetch_add(1, Ordering::Relaxed);
    });
    let cost = async || {
        let (before, asked) = (statements.load(Ordering::Relaxed), agent.runs().len());
        let shown = show(&state, &*host, &hub).await;
        let cost = statements.load(Ordering::Relaxed) - before;
        ((cost, agent.runs().len() - asked), shown)
    };
    let (few, _) = cost().await;
    assert_eq!(few.1, 1);
    for statement in [
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
         INSERT INTO operations (id, node, kind, params, status, result, error, error_code, created_at, finished_at)
         SELECT printf('00000000-0000-4000-8000-%012d', i), (SELECT id FROM nodes WHERE name = 'services'), 'node.action',
             '{\"secret\": \"synthetic-hunter2\"}', 'failed', '\"synthetic-hunter2\"', 'synthetic-hunter2', 'synthetic.failed',
             '2026-12-30 09:00:00+00:00', '2026-12-30 09:30:00+00:00' FROM n",
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
         INSERT INTO tasks (project_id, number, title, brief, status, created_at, updated_at, ended_at, attention_reason, attention_message, attention_since)
         SELECT 42, i, 'Task ' || i, 'synthetic-hunter2', CASE WHEN i % 2 THEN 'cancelled' ELSE 'reviewing' END, 't', 't',
             CASE WHEN i % 2 THEN '2026-12-30 08:00:00+00:00' END, CASE WHEN i % 2 THEN NULL ELSE 'check_failed' END,
             'synthetic-hunter2', CASE WHEN i % 2 THEN NULL ELSE '2026-12-30 08:00:00+00:00' END FROM n",
    ] {
        db::sql(statement).unwrap().statement().await.unwrap();
    }
    let (many, shown) = cost().await;
    assert_eq!(many, few);
    let names = |list: &Value| -> Vec<_> {
        let found = list["found"].as_array().unwrap().iter();
        found
            .map(|one| {
                (
                    one["name"].clone(),
                    one["ref"]["id"].clone(),
                    one["code"].clone(),
                )
            })
            .collect()
    };
    let blockers = names(&shown["now"]["blockers"]);
    assert_eq!(shown["now"]["blockers"]["count"], 150);
    assert_eq!(blockers.len(), 5);
    assert_eq!(
        (&blockers[0].0, &blockers[0].2),
        (&json!("Task 2"), &json!("check_failed"))
    );
    let cancelled = names(&shown["items"]["cancelled_tasks"]);
    assert_eq!((cancelled.len(), &cancelled[0].0), (5, &json!("Task 299")));
    assert_eq!(shown["items"]["failed_operations"]["more"], true);
    // No key, account, brief, message or result comes along.
    for secret in ["hunter2", EMAIL, "synthetic.json"] {
        assert!(!shown.to_string().contains(secret), "{secret}");
    }

    // A caller without Hub access is told nothing about the fleet, and these sources are not asked for it.
    let limited = show(&state, &*host, &caller(EXPORTER).await).await;
    assert_eq!(limited["scope"], "granted");
    for source in ["ai_limits", "blockers", "cancelled_tasks"] {
        assert_eq!(limited["sources"][source], gap("fleet_access_required"));
    }
    assert_eq!(limited["now"]["ai_limits"], Value::Null);
    assert_eq!(series(&limited, "tokens", "input"), Value::Null);
    assert_eq!(limited["models"], Value::Null);
    assert_eq!(
        limited["omitted"],
        json!(["multi_node_operations", "operation_seconds", "tokens"])
    );
    assert_eq!(limited["items"]["failed_operations"]["found"], json!([]));

    for (path, code) in [
        ("", 422),
        ("?period=1h", 422),
        ("?period=24h&scope=fleet", 422),
        ("?period=24h", 200),
    ] {
        let response = app.get(format!("/api/v1/insights/dashboard{path}")).await;
        response.assert_status(code);
    }
    let over_mcp = tool(app, "insights-dashboard", json!({"period": "7d"})).await;
    // The agent says too much about a week, so nothing of that is shown.
    assert_eq!(over_mcp["data"]["sources"]["metrics"], gap("unavailable"));
    assert_eq!(over_mcp["data"]["buckets"], 56);
}

type Change = fn(&dashboard::Query, &mut dashboard::Reply);

/// What the agent of [`testing_known`] leaves out of an answer that has everything.
struct Left(Arc<Mutex<Change>>);

/// An agent that knows everything about both windows, but for what [`Left`] takes away.
fn testing_known() -> Application {
    let left: Arc<Mutex<Change>> = Arc::new(Mutex::new(|_, _| {}));
    let change = Arc::clone(&left);
    let builder = crate::app::testing_builder(move |state| {
        let change = Arc::clone(&change);
        let agent = Agent::new(move |kind, params| {
            if kind != rpc::kind::METRICS_DASHBOARD {
                return Ok(json!({}));
            }
            let query: dashboard::Query = serde_json::from_value(params.clone()).unwrap();
            let mut reply = known(&query);
            (*change.lock().unwrap())(&query, &mut reply);
            Ok(serde_json::to_value(reply).unwrap())
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    });
    crate::app::testing_mcp_from(builder.with_services(move |services| {
        services.instance(Left(Arc::clone(&left)));
    }))
}

fn whole(value: f64) -> dashboard::Count {
    dashboard::Count::new(Some(value), BTreeSet::new())
}

fn missing(reason: dashboard::Reason) -> dashboard::Count {
    dashboard::Count::new(None, BTreeSet::from([reason]))
}

/// What got done in Project `id`: as many tasks as its number, after half of them, and one deploy after none.
fn project(id: i64) -> dashboard::ProjectResults {
    let both = |previous: f64, current: f64| dashboard::Compared {
        current: whole(current),
        previous: whole(previous),
        change: dashboard::Change::between(&whole(previous), &whole(current)),
    };
    dashboard::ProjectResults {
        id,
        completed_tasks: both(id as f64 / 2.0, id as f64),
        succeeded_deploys: both(0.0, 1.0),
    }
}

/// How the Operations of `kind` went. Only the whole fleet has the times.
fn kind(query: &dashboard::Query, kind: &str) -> dashboard::KindResults {
    let both = |previous: f64, current: f64| dashboard::Compared {
        current: whole(current),
        previous: whole(previous),
        change: dashboard::Change::between(&whole(previous), &whole(current)),
    };
    let time = |previous, current| {
        if query.reach.fleet {
            both(previous, current)
        } else {
            dashboard::Compared::gap(dashboard::Reason::FleetAccessRequired)
        }
    };
    dashboard::KindResults {
        kind: kind.into(),
        finished: both(8.0, 12.0),
        failed: both(0.0, 3.0),
        p50: time(4.0, 6.0),
        p95: time(40.0, 60.0),
    }
}

/// An answer without any gap: every series, one model, each Project, one kind of Operations, and each machine with its volume.
fn known(query: &dashboard::Query) -> dashboard::Reply {
    use dashboard::{
        Change, Disk, Forecast, MAX_PROJECTS, Metric, ModelTokens, Models, NoForecast,
        OperationKinds, Projects, Reply, Series, Volume,
    };

    let scraped = "2026-12-30T10:41:31Z".parse().unwrap();
    let mut reply = Reply::assemble(query, Some(scraped), |_, _, _| whole(0.5));
    reply.models = query.reach.fleet.then(|| Models {
        found: vec![ModelTokens {
            provider: "synthetic".into(),
            model: "old".into(),
            current: whole(4.0),
            previous: whole(2.0),
            change: Change::between(&whole(2.0), &whole(4.0)),
        }],
        reasons: BTreeSet::new(),
    });
    let reached = &query.reach.projects;
    reply.projects = Some(Projects {
        found: reached
            .iter()
            .take(MAX_PROJECTS)
            .map(|id| project(*id))
            .collect(),
        more: reached.len() > MAX_PROJECTS,
        reasons: BTreeSet::new(),
    });
    let mut kinds = OperationKinds::gap(query, dashboard::Reason::Unavailable);
    if OperationKinds::reached(query) {
        let one = kind(query, "node.converge");
        kinds.mean = one.p50.clone();
        kinds.found.push(one);
        kinds.reasons.clear();
    }
    reply.operation_kinds = Some(kinds);
    for machine in &mut reply.machines {
        machine.newest_scrape = Some(scraped);
        machine.cpu = Series::build(query, Metric::Cpu, "busy", |_| whole(0.5));
        machine.memory = Series::build(query, Metric::Memory, "used", |_| whole(0.5));
        machine.disk = Disk {
            fullest: Some(Volume {
                mountpoint: "/".into(),
                size_bytes: 100.0,
                available_bytes: 50.0,
                used: 0.5,
                // That there is no forecast yet is no gap: the volume itself is known.
                forecast: Forecast::None {
                    reason: NoForecast::MissingHistory,
                },
            }),
            reasons: BTreeSet::new(),
        };
    }
    reply
}

/// Takes one window of every series, of the machines too.
fn one_window(reply: &mut dashboard::Reply, current: bool) {
    let gap = || missing(dashboard::Reason::MissedScrapes);
    let machines = reply.machines.iter_mut();
    let machines = machines.flat_map(|one| [&mut one.cpu, &mut one.memory]);
    for series in reply.series.iter_mut().chain(machines) {
        series.change = None;
        if current {
            series.current = gap();
            series.buckets.iter_mut().for_each(|one| one.count = gap());
        } else {
            series.previous = gap();
            series.earlier.iter_mut().for_each(|one| *one = gap());
        }
    }
}

/// Takes all that was read, for `reason`.
fn nothing(query: &dashboard::Query, reply: &mut dashboard::Reply, reason: dashboard::Reason) {
    let scraped = reply.newest_scrape;
    *reply = dashboard::Reply::gap(query, reason);
    reply.newest_scrape = scraped;
}

/// A model that was first used after the previous window ended, or not since.
fn model(reply: &mut dashboard::Reply, current: dashboard::Count, previous: dashboard::Count) {
    reply
        .models
        .as_mut()
        .unwrap()
        .found
        .push(dashboard::ModelTokens {
            provider: "synthetic".into(),
            model: "other".into(),
            change: dashboard::Change::between(&previous, &current),
            current,
            previous,
        });
}

/// Metrics is available only when every number it can have is there in both windows, of every series, model and machine. What it
/// does know stays, with its gaps and the time of the last scrape.
#[laravel::test(app = testing_known)]
async fn dashboard_metrics_are_partial_while_any_number_of_either_window_is_missing(
    app: Application,
) {
    use dashboard::{Period, Reason};

    seed_metrics_node(&app).await;
    db::sql(
        "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
         VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'synthetic', 'ready')",
    )
    .unwrap()
    .bind(NODE)
    .statement()
    .await
    .unwrap();
    add_project(42, "Shop", NODE).await;
    let state = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let left = app.resolve::<Left>().await;
    let caller = crate::access::caller(SERVING_IP.into())
        .await
        .unwrap()
        .unwrap();
    let now = "2026-12-30T10:42:05Z".parse().unwrap();
    let show = async |period: Period, change: Change| {
        *left.0.lock().unwrap() = change;
        let read = crate::api::insights::read(&state, &*host, &caller, period, now).await;
        let shown = serde_json::to_value(read.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };
    let scraped = "2026-12-30T10:41:31Z";
    let is = |status: &str, reason: Value| json!({"status": status, "reason": reason, "observed_at": scraped});
    let (available, partial) = (is("available", json!(null)), is("partial", json!(null)));

    let mut wrong = Vec::new();
    let mut check = |name: &str, shown: &Value, expected: &Value| {
        let found = &shown["sources"]["metrics"];
        if found != expected {
            wrong.push(format!("{name}: {found}, not {expected}"));
        }
    };
    for period in [Period::Day, Period::Week, Period::Month] {
        let shown = show(period, |_, _| {}).await;
        check("everything", &shown, &available);
    }

    // The case of a fleet that starts to use another model: its tokens by type are complete, and the model has no past.
    let shown = show(Period::Day, |_, reply| {
        model(reply, whole(7.0), missing(Reason::Absent));
    })
    .await;
    check("a new model", &shown, &partial);
    let new = &shown["models"]["found"][1];
    assert_eq!(
        new["current"],
        json!({"value": 7.0, "coverage": "complete", "reasons": []})
    );
    assert_eq!(
        new["previous"],
        json!({"value": null, "coverage": "gap", "reasons": ["absent"]})
    );
    assert_eq!(new["change"], Value::Null);
    assert_eq!(shown["models"]["reasons"], json!([]));
    let tokens = shown["series"].as_array().unwrap().iter();
    let mut tokens = tokens.filter(|one| one["metric"] == "tokens");
    assert!(tokens.all(|one| one["previous"]["coverage"] == "complete"));

    let partly: [(&str, Change); 17] = [
        ("a kind that is new", |_, reply| {
            let kind = &mut reply.operation_kinds.as_mut().unwrap().found[0];
            (kind.failed.previous, kind.failed.change) = (missing(Reason::Absent), None);
        }),
        ("a time that is not known", |_, reply| {
            let kind = &mut reply.operation_kinds.as_mut().unwrap().found[0];
            (kind.p95.previous, kind.p95.change) = (missing(Reason::MissedScrapes), None);
        }),
        ("a time of a part of the window", |_, reply| {
            let kind = &mut reply.operation_kinds.as_mut().unwrap().found[0];
            let short = dashboard::Count::new(Some(3.0), BTreeSet::from([Reason::MissedScrapes]));
            (kind.p95.current, kind.p95.change) = (short, None);
        }),
        ("no mean", |_, reply| {
            let kinds = reply.operation_kinds.as_mut().unwrap();
            kinds.mean = dashboard::Compared::gap(Reason::MissedScrapes);
        }),
        ("no kind could be read", |query, reply| {
            let gap = dashboard::OperationKinds::gap(query, Reason::TimedOut);
            reply.operation_kinds = Some(gap);
        }),
        ("a project that is new", |_, reply| {
            let tasks = &mut reply.projects.as_mut().unwrap().found[0].completed_tasks;
            (tasks.previous, tasks.change) = (missing(Reason::Absent), None);
        }),
        ("no project could be read", |query, reply| {
            reply.projects = Some(dashboard::Projects::gap(query, Reason::TimedOut));
        }),
        ("a model that is used no more", |_, reply| {
            model(reply, missing(Reason::Absent), whole(7.0));
        }),
        ("a model that is partly observed", |_, reply| {
            let short = dashboard::Count::new(Some(3.0), BTreeSet::from([Reason::UnknownStart]));
            model(reply, whole(7.0), short);
        }),
        ("no model could be read", |_, reply| {
            reply.models = Some(dashboard::Models::gap(Reason::TimedOut));
        }),
        ("one bucket of the current window", |_, reply| {
            reply.series[0].buckets[3].count = missing(Reason::MissedScrapes);
        }),
        ("one bucket of the previous window", |_, reply| {
            reply.machines[0].cpu.earlier[3] = missing(Reason::MissedScrapes);
        }),
        ("no volume of a machine", |_, reply| {
            reply.machines[0].disk = dashboard::Disk::gap(Reason::Absent);
        }),
        ("only the current window", |_, reply| {
            one_window(reply, false)
        }),
        ("only the previous window", |_, reply| {
            one_window(reply, true)
        }),
        ("only a volume", |query, reply| {
            let disk = reply.machines[0].disk.clone();
            nothing(query, reply, Reason::TimedOut);
            reply.machines[0].disk = disk;
        }),
        ("only the past of a model", |query, reply| {
            nothing(query, reply, Reason::TimedOut);
            reply.models.as_mut().unwrap().reasons.clear();
            model(reply, missing(Reason::Absent), whole(7.0));
        }),
    ];
    for (name, change) in partly {
        let shown = show(Period::Day, change).await;
        check(name, &shown, &partial);
        let machine = &shown["machines"][0];
        for series in [&shown["series"][0], &machine["cpu"], &machine["memory"]] {
            let (current, previous) = (&series["current"], &series["previous"]);
            match name {
                "only the current window" => {
                    assert_eq!(
                        json!([current["value"], current["values"][0]]),
                        json!([0.5, 0.5])
                    );
                    assert_eq!(previous["value"], Value::Null);
                    assert_eq!(previous["reasons"], json!(["missed_scrapes"]));
                }
                "only the previous window" => {
                    assert_eq!(
                        json!([previous["value"], previous["values"][0]]),
                        json!([0.5, 0.5])
                    );
                    assert_eq!(current["value"], Value::Null);
                    assert_eq!(current["reasons"], json!(["missed_scrapes"]));
                }
                _ => {}
            }
        }
        if name == "a time of a part of the window" {
            let expected =
                json!({"value": 3.0, "coverage": "incomplete", "reasons": ["missed_scrapes"]});
            let kind = &shown["operation_kinds"]["found"][0];
            assert_eq!(kind["p95"]["current"], expected);
        }
    }

    // That nothing finished is all there is to know about how long it took.
    let shown = show(Period::Day, |_, reply| {
        for series in &mut reply.series {
            if series.metric == dashboard::Metric::OperationSeconds {
                series.change = None;
                series.previous = missing(Reason::NoEvents);
                series.earlier.fill(missing(Reason::NoEvents));
            }
        }
    })
    .await;
    check("nothing finished", &shown, &available);

    // Deploys succeeded and no merge is known to have come with them: there are none, and no time that they took.
    let shown = show(Period::Day, |query, reply| {
        use dashboard::{Metric, Series};
        for series in &mut reply.series {
            let count = match series.metric {
                Metric::DeliveredMerges => whole(0.0),
                Metric::MergeToProductionSeconds => missing(Reason::NoEvents),
                _ => continue,
            };
            *series = Series::build(query, series.metric, &series.group, |_| count.clone());
        }
    })
    .await;
    check("no merge was matched", &shown, &available);
    let one = |metric: &str, group: &str| {
        let mut all = shown["series"].as_array().unwrap().iter();
        let own = all.find(|one| one["metric"] == metric && one["group"] == group);
        own.unwrap().clone()
    };
    assert_eq!(
        one("production_deploys", "succeeded")["current"]["value"],
        0.5
    );
    assert_eq!(one("delivered_merges", "matched")["current"]["value"], 0.0);
    for quantile in ["p50", "p95"] {
        let time = one("merge_to_production_seconds", quantile);
        for window in ["current", "previous"] {
            assert_eq!(time[window]["value"], Value::Null);
            assert_eq!(time[window]["values"], json!(vec![Value::Null; 24]));
            assert_eq!(time[window]["coverage"], "gap");
            assert_eq!(time[window]["reasons"], json!(["no_events"]));
        }
        assert_eq!(time["change"], Value::Null);
    }

    // Without any number the reason says why, and the last scrape is still known.
    let shown = show(Period::Day, |query, reply| {
        nothing(query, reply, Reason::TimedOut)
    })
    .await;
    check(
        "all of it is late",
        &shown,
        &is("unavailable", json!("timed_out")),
    );
    let shown = show(Period::Day, |query, reply| {
        nothing(query, reply, Reason::MissedScrapes)
    })
    .await;
    check(
        "nothing was scraped long enough",
        &shown,
        &is("unavailable", json!("unavailable")),
    );

    // The machines have exporters of their own. When only the counters were not scraped of late, the newest scrape is one of those.
    let shown = show(Period::Day, |_, reply| {
        reply.newest_scrape = None;
        one_window(reply, true);
        let first = &mut reply.machines[0];
        first.cpu = dashboard::Series {
            change: None,
            ..first.memory.clone()
        };
        first.cpu.metric = dashboard::Metric::Cpu;
        first.cpu.group = "busy".into();
    })
    .await;
    check("only a machine was scraped", &shown, &partial);
    assert_eq!(wrong, Vec::<String>::new());
}

async fn add_project(id: i64, name: &str, node: &str) {
    db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, node, created_at, updated_at)
             VALUES (?1, ?2, 'p' || ?1, 'p' || ?1, 'laravel', 'public', (SELECT id FROM nodes WHERE name = ?3), ?4, ?4)",
    )
    .unwrap()
    .bind(id)
    .bind(name)
    .bind(node)
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

/// The Hub asks about the Projects that a reader reaches and names those in the answer. What the reader does not reach is not
/// there, in no list, count or reason, also when the node says something about it.
#[laravel::test(app = testing_known)]
async fn the_dashboard_names_the_projects_that_its_reader_reaches(app: Application) {
    const IDLE: &str = "idle";
    let idle_ip = Ipv4Addr::new(10, 44, 0, 12);

    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    seed_node(&app, IDLE, idle_ip).await;
    db::sql(
        "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
         VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'synthetic', 'ready')",
    )
    .unwrap()
    .bind(NODE)
    .statement()
    .await
    .unwrap();
    add_project(42, "Shop", EXPORTER).await;
    add_project(43, "Newsletter", NODE).await;
    // It is on no node, so only the fleet has it.
    add_project(44, "Handbook", "none").await;
    let state = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let left = app.resolve::<Left>().await;
    let agent = state.bus.agent().unwrap();
    let now = "2026-12-30T10:42:05Z".parse().unwrap();
    let show = async |ip: Ipv4Addr, change: Change| {
        *left.0.lock().unwrap() = change;
        let caller = crate::access::caller(ip.into()).await.unwrap().unwrap();
        let period = dashboard::Period::Day;
        let read = crate::api::insights::read(&state, &*host, &caller, period, now).await;
        let shown = serde_json::to_value(read.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        let asked = agent.runs().pop().unwrap();
        (shown, asked.params["reach"]["projects"].clone())
    };
    let names = |shown: &Value| -> Vec<(Value, Value)> {
        let found = shown["projects"]["found"].as_array().unwrap().iter();
        found
            .map(|one| (one["ref"].clone(), one["name"].clone()))
            .collect()
    };
    let named = |id: i64, name: &str| (json!({"type": "project", "id": id}), json!(name));
    let (shop, newsletter, handbook) = (
        named(42, "Shop"),
        named(43, "Newsletter"),
        named(44, "Handbook"),
    );

    let (all, asked) = show(SERVING_IP, |_, _| {}).await;
    assert_eq!(asked, json!([42, 43, 44]));
    assert_eq!(names(&all), [shop.clone(), newsletter, handbook.clone()]);
    assert_eq!(all["projects"]["more"], false);
    assert_eq!(
        all["projects"]["found"][0]["completed_tasks"],
        json!({
            "current": {"value": 42.0, "coverage": "complete", "reasons": []},
            "previous": {"value": 21.0, "coverage": "complete", "reasons": []},
            "change": {"difference": 21.0, "ratio": 1.0},
        })
    );
    assert_eq!(
        all["projects"]["found"][0]["succeeded_deploys"]["change"],
        json!({"difference": 1.0, "ratio": null})
    );

    // One of three, and nothing about the others.
    let (own, asked) = show(EXPORTER_IP, |_, _| {}).await;
    assert_eq!((asked, names(&own)), (json!([42]), vec![shop.clone()]));
    assert_eq!(own["projects"]["more"], false);
    assert_eq!(own["projects"]["reasons"], json!([]));
    assert_eq!(own["sources"]["metrics"]["status"], "available");
    for other in ["Newsletter", "Handbook"] {
        assert!(!own.to_string().contains(other), "{own}");
    }
    let nothing = json!({"found": [], "more": false, "reasons": []});
    let (none, asked) = show(idle_ip, |_, _| {}).await;
    assert_eq!((asked, &none["projects"]), (json!([]), &nothing));

    // A reader without any misses nothing either in the answer of an agent that does not know the list yet. Another one is told.
    let (none, _) = show(idle_ip, |_, reply| reply.projects = None).await;
    assert_eq!(none["projects"], nothing);
    assert_eq!(none["sources"], own["sources"]);
    let (unread, _) = show(EXPORTER_IP, |_, reply| reply.projects = None).await;
    assert_eq!(unread["projects"]["reasons"], json!(["unavailable"]));
    assert_eq!(unread["series"], own["series"]);

    // A node that names another Project has not answered the question.
    let (wrong, _) = show(EXPORTER_IP, |_, reply| {
        reply.projects.as_mut().unwrap().found.push(project(43));
    })
    .await;
    assert_eq!(names(&wrong), []);
    assert_eq!(wrong["projects"]["reasons"], json!(["unavailable"]));
    assert!(!wrong.to_string().contains("Newsletter"));
    // A gap is shown with its reason, and never as zero.
    let (short, _) = show(EXPORTER_IP, |_, reply| {
        let tasks = &mut reply.projects.as_mut().unwrap().found[0].completed_tasks;
        (tasks.previous, tasks.change) = (missing(dashboard::Reason::Absent), None);
    })
    .await;
    let tasks = &short["projects"]["found"][0]["completed_tasks"];
    assert_eq!(
        (&tasks["previous"], &tasks["change"]),
        (
            &json!({"value": null, "coverage": "gap", "reasons": ["absent"]}),
            &Value::Null
        )
    );

    // A deleted Project is asked about no more.
    let delete = async |id: i64| {
        let delete = db::sql("DELETE FROM projects WHERE id = ?1").unwrap();
        delete.bind(id).statement().await.unwrap();
    };
    delete(43).await;
    let (left_over, asked) = show(SERVING_IP, |_, _| {}).await;
    assert_eq!(asked, json!([42, 44]));
    assert_eq!(names(&left_over), [shop, handbook]);
    assert_eq!(left_over["series"], all["series"]);
}

/// The kinds of Operations are shown as the node says them. The whole fleet has their times, and a reader of a part is told why it
/// has none, which is no gap in its answer. An agent that does not know the list yet did not say that there are none.
#[laravel::test(app = testing_known)]
async fn the_dashboard_gives_the_times_of_each_kind_to_the_whole_fleet_only(app: Application) {
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    db::sql(
        "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
         VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'synthetic', 'ready')",
    )
    .unwrap()
    .bind(NODE)
    .statement()
    .await
    .unwrap();
    let state = state(&app).await;
    let host = app.resolve::<dyn Host>().await;
    let left = app.resolve::<Left>().await;
    let now = "2026-12-30T10:42:05Z".parse().unwrap();
    let show = async |ip: Ipv4Addr, change: Change| {
        *left.0.lock().unwrap() = change;
        let caller = crate::access::caller(ip.into()).await.unwrap().unwrap();
        let period = dashboard::Period::Day;
        let read = crate::api::insights::read(&state, &*host, &caller, period, now).await;
        let shown = serde_json::to_value(read.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };
    let count = |value: f64| json!({"value": value, "coverage": "complete", "reasons": []});
    let both = |previous: f64, current: f64, ratio: Value| {
        json!({
            "current": count(current),
            "previous": count(previous),
            "change": {"difference": current - previous, "ratio": ratio},
        })
    };
    let refused = json!({"value": null, "coverage": "gap", "reasons": ["fleet_access_required"]});
    let refused = json!({"current": refused, "previous": refused, "change": null});
    let (finished, failed) = (both(8.0, 12.0, json!(0.5)), both(0.0, 3.0, json!(null)));

    let all = show(SERVING_IP, |_, _| {}).await;
    let (median, slow) = (both(4.0, 6.0, json!(0.5)), both(40.0, 60.0, json!(0.5)));
    assert_eq!(
        all["operation_kinds"],
        json!({
            "found": [{"kind": "node.converge", "finished": finished, "failed": failed, "p50": median, "p95": slow}],
            "more": false,
            "mean": median,
            "reasons": [],
        })
    );
    let own = show(EXPORTER_IP, |_, _| {}).await;
    assert_eq!(
        own["operation_kinds"],
        json!({
            "found": [{"kind": "node.converge", "finished": finished, "failed": failed, "p50": refused, "p95": refused}],
            "more": false,
            "mean": refused,
            "reasons": [],
        })
    );
    assert_eq!(own["sources"]["metrics"]["status"], "available");

    let unread = show(EXPORTER_IP, |_, reply| reply.operation_kinds = None).await;
    let expected = json!({"found": [], "more": false, "mean": refused, "reasons": ["unavailable"]});
    assert_eq!(unread["operation_kinds"], expected);
    assert_eq!(unread["sources"]["metrics"]["status"], "partial");
    for kept in ["series", "projects", "machines", "now"] {
        assert_eq!(unread[kept], own[kept], "{kept}");
    }
    // A node that gives this reader a time has not answered its question.
    let wrong = show(EXPORTER_IP, |_, reply| {
        let kinds = reply.operation_kinds.as_mut().unwrap();
        kinds.mean = kinds.found[0].finished.clone();
    })
    .await;
    assert_eq!(wrong["operation_kinds"], expected);
}

/// The node's answer as it really travels: as JSON over the message bus. The Hub shows its numbers as they are, and checks only
/// that they answer the question and compare nothing across a restore.
#[laravel::test(app = testing)]
async fn a_dashboard_answer_keeps_its_change_over_the_message_bus(app: Application) {
    use dashboard::{Count, Period, Query, Reach, Reason, Reply, Scope};
    use orbit_bus_proto::fleet;

    seed_metrics_node(&app).await;
    let state = (*state(&app).await).clone();
    let bus = crate::live_bus::LiveBus::serving(&state).await;
    let agent = bus.join(&state, NODE).await;
    let node = crate::live_bus::identity(NODE).await;
    // The previous window counted 11 and the current one 1. A question about Project 2 gets that change
    // across a restore, and one about Project 3 across a gap that the node found short enough.
    let subject = fleet::to_node(&node, fleet::RPC);
    let serving = agent.serve_calls(&subject, |request| async move {
        let request: rpc::Request = serde_json::from_slice(&request.payload).unwrap();
        let asked: Query = serde_json::from_value(request.params.clone()).unwrap();
        let (now, before) = (asked.current().start, asked.previous().start);
        let mut reply = Reply::build(&asked, None, |_, _, hour| {
            let count = [(now, 1.0), (before, 11.0)];
            let count = count.iter().find(|(start, _)| *start == hour.start);
            Count::new(Some(count.map_or(0.0, |(_, n)| *n)), BTreeSet::new())
        });
        for (id, reason) in [(2, Reason::Restored), (3, Reason::MissedScrapes)] {
            if asked.scope == (Scope::Project { id }) {
                reply.series[0].previous = Count::new(Some(11.0), BTreeSet::from([reason]));
            }
        }
        Ok(serde_json::to_vec(&rpc::Answer::Ok(reply)).unwrap().into())
    });
    let _serving = serving.await.unwrap();

    let host = app.resolve::<dyn Host>().await;
    let ask = async |id| {
        let query = Query {
            scope: Scope::Project { id },
            epoch: uuid::Uuid::from_u128(1),
            reach: Reach {
                projects: vec![id],
                ..Reach::default()
            },
            end: "2026-12-30T10:42:05Z".parse().unwrap(),
            period: Period::Day,
        };
        let reply = host.metrics_dashboard(&node, &query).await.unwrap();
        (query, reply)
    };
    let (_, reply) = ask(1).await;
    for series in &reply.series {
        assert_eq!(
            (series.previous.value, series.current.value),
            (Some(11.0), Some(1.0))
        );
        let change = series.change.unwrap();
        assert_eq!(change.difference, -10.0);
        assert!((change.ratio.unwrap() + 10.0 / 11.0).abs() < 1e-12);
    }
    let (query, reply) = ask(2).await;
    assert_eq!(reply, Reply::gap(&query, Reason::Unavailable));
    let (_, reply) = ask(3).await;
    let change = reply.series[0].change.unwrap();
    assert_eq!(change.difference, -10.0);
    agent.close().await;
}

/// A scrape of the message bus by the peer at `ip`, which is always one that succeeds.
async fn scrape_bus(app: &Application, ip: Ipv4Addr) -> String {
    let scraped = app.get(BUS).with_ip(ip).await;
    scraped
        .assert_ok()
        .assert_header("cache-control", "no-store")
        .assert_header("content-type", "text/plain; version=0.0.4; charset=utf-8");
    scraped.text()
}

/// The value of the sample `name`, which has to be there once.
fn sample(text: &str, name: &str) -> f64 {
    let of = |line: &str| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok();
    let found: Vec<f64> = text.lines().filter_map(of).collect();
    assert_eq!(found.len(), 1, "{name} in {text}");
    found[0]
}

/// The bus told nothing for the scrape `text`: all that is there is what the Hub counted itself.
fn assert_bus_is_silent(text: &str, connected: bool) {
    assert_eq!(
        sample(text, "orbit_bus_hub_connected"),
        f64::from(u8::from(connected))
    );
    assert_eq!(sample(text, "orbit_bus_inspect_up"), 0.0);
    for line in text.lines().filter(|line| !line.starts_with('#')) {
        assert!(
            line.starts_with("orbit_bus_hub_") || line.starts_with("orbit_bus_inspect_up "),
            "{line}"
        );
    }
}

/// What the Hub counted of its calls and connections, without whether it is connected.
fn hub_counts(text: &str) -> Vec<&str> {
    let counts = text.lines().filter(|line| {
        line.starts_with("orbit_bus_hub_") && !line.starts_with("orbit_bus_hub_connected ")
    });
    counts.collect()
}

/// A scrape shows the bus as it is now. While that is silent or gone it still succeeds, with the Hub's own counts and no older
/// value of the bus.
#[laravel::test(app = testing)]
async fn a_bus_scrape_tells_the_state_of_now_or_that_there_is_none(app: Application) {
    use orbit_bus_proto::fleet;

    const OK: &str = r#"orbit_bus_hub_calls_total{outcome="ok"}"#;
    const COUNT: &str = "orbit_bus_hub_call_duration_seconds_count";

    seed_metrics_node(&app).await;
    let state = (*state(&app).await).clone();
    let mut bus = crate::live_bus::LiveBus::serving(&state).await;
    let agent = bus.join(&state, NODE).await;
    let node = crate::live_bus::identity(NODE).await;
    let subject = fleet::to_node(&node, fleet::RPC);
    let serving = agent.serve_calls(&subject, |request| async move {
        let request: rpc::Request = serde_json::from_slice(&request.payload).unwrap();
        let asked: dashboard::Query = serde_json::from_value(request.params.clone()).unwrap();
        let reply = dashboard::Reply::gap(&asked, dashboard::Reason::Unavailable);
        Ok(serde_json::to_vec(&rpc::Answer::Ok(reply)).unwrap().into())
    });
    let _serving = serving.await.unwrap();

    // The Hub itself reads it here. It has access without running Metrics.
    let scrape = async || scrape_bus(&app, SERVING_IP).await;
    let before = scrape().await;
    let query = dashboard::Query {
        scope: dashboard::Scope::Project { id: 1 },
        epoch: uuid::Uuid::from_u128(1),
        reach: dashboard::Reach {
            projects: vec![1],
            ..dashboard::Reach::default()
        },
        end: "2026-12-30T10:42:05Z".parse().unwrap(),
        period: dashboard::Period::Day,
    };
    let host = app.resolve::<dyn Host>().await;
    host.metrics_dashboard(&node, &query).await.unwrap();

    let live = scrape().await;
    for one in ["orbit_bus_hub_connected", "orbit_bus_inspect_up"] {
        assert_eq!(sample(&live, one), 1.0);
    }
    for count in [OK, COUNT] {
        assert_eq!(sample(&live, count), sample(&before, count) + 1.0);
    }
    for (role, count) in [("hub", 1.0), ("node", 1.0), ("bus", 0.0), ("user", 0.0)] {
        let series = format!("orbit_bus_connections{{role=\"{role}\"}}");
        assert_eq!(sample(&live, &series), count, "{role}");
    }
    assert_eq!(sample(&live, "orbit_bus_nodes_online"), 1.0);
    assert_eq!(sample(&live, "orbit_bus_directory_loaded"), 1.0);
    assert!(sample(&live, "orbit_bus_directory_principals") >= 2.0);
    assert!(sample(&live, "orbit_bus_services") >= 1.0);
    for counter in [
        "messages_delivered",
        "messages_missed",
        "quota_refused",
        "forbidden",
        "connections_refused",
        "connections_revoked",
    ] {
        assert!(sample(&live, &format!("orbit_bus_{counter}_total")) >= 0.0);
    }
    // The bus told who is on it and from where. A scrape has neither, and no label that could hold it.
    for private in [node.as_str(), "127.0.0.1"] {
        assert!(!live.contains(private), "{private} in {live}");
    }
    let samples = live.lines().filter(|line| !line.starts_with('#'));
    let labels: BTreeSet<_> = samples
        .filter_map(|line| line.split_once('{')?.1.split_once('='))
        .map(|(label, _)| label)
        .collect();
    assert_eq!(labels, BTreeSet::from(["le", "outcome", "role"]));

    // The network to the bus is cut. The Hub does not know that yet, and the scrape gives up before it does.
    bus.reachable(false);
    let silent = scrape().await;
    assert_bus_is_silent(&silent, true);
    assert_eq!(
        hub_counts(&silent),
        hub_counts(&live),
        "a scrape is no call"
    );

    bus.reachable(true);
    bus.stop().await;
    crate::live_bus::eventually(async || sample(&scrape().await, "orbit_bus_hub_connected") == 0.0)
        .await;
    let away = scrape().await;
    assert_bus_is_silent(&away, false);
    assert!(sample(&away, OK) >= sample(&live, OK));
    agent.close().await;
}

/// The Hub is updated before the agents. The answer of one that does not know the list of Projects yet, as it sent it, keeps all
/// that is in it, and the list alone could not be read. A list that is there is checked all the same.
#[laravel::test(app = testing)]
async fn the_dashboard_keeps_the_answer_of_an_agent_without_the_list_of_projects(app: Application) {
    // With a list the same answer is whole. A list with a Project that the reader does not reach makes it none.
    let [shown, named, refused] = older_answers(
        &app,
        include_str!("../../../proto/tests/fixtures/dashboard-reply-before-projects.json"),
        [7, 8].map(|id| added_kinds(1) + &added_project(id)),
    )
    .await;
    let unread = json!({"found": [], "more": false, "reasons": ["unavailable"]});
    assert_eq!(shown["projects"], unread);
    assert_eq!(shown["sources"]["metrics"]["status"], "partial");
    assert_eq!(named["projects"]["found"][0]["name"], "Shop");
    assert_eq!(named["sources"]["metrics"]["status"], "available");
    assert_eq!(refused["projects"], unread);
    assert_eq!(refused["sources"]["metrics"]["status"], "unavailable");
    assert_eq!(refused["series"][0]["current"]["value"], Value::Null);
}

/// The same for an agent that knows the Projects, and not the kinds of Operations.
#[laravel::test(app = testing)]
async fn the_dashboard_keeps_the_answer_of_an_agent_without_the_list_of_kinds(app: Application) {
    const SENT: &str =
        include_str!("../../../proto/tests/fixtures/dashboard-reply-before-operation-kinds.json");

    // It is on no node, so only the fleet has it.
    add_project(8, "Newsletter", "none").await;
    // More kinds than fit make the answer none.
    let lists = [1, 21].map(added_kinds);
    let [shown, named, refused] = older_answers(&app, SENT, lists).await;
    let unread = |reason: &str| {
        let gap = json!({"value": null, "coverage": "gap", "reasons": [reason]});
        let mean = json!({"current": gap, "previous": gap, "change": null});
        json!({"found": [], "more": false, "mean": mean, "reasons": [reason]})
    };
    assert_eq!(shown["operation_kinds"], unread("unavailable"));
    assert_eq!(shown["sources"]["metrics"]["status"], "partial");
    let sent: Value = serde_json::from_str(SENT).unwrap();
    let mut projects = sent["projects"].clone();
    for (project, name) in Iterator::zip(
        projects["found"].as_array_mut().unwrap().iter_mut(),
        ["Newsletter", "Shop"],
    ) {
        let project = project.as_object_mut().unwrap();
        let id = project.remove("id").unwrap();
        project.insert("ref".into(), json!({"type": "project", "id": id}));
        project.insert("name".into(), name.into());
    }
    assert_eq!(shown["projects"], projects);

    assert_eq!(named["projects"], projects);
    assert_eq!(named["operation_kinds"]["found"][0]["kind"], "synthetic.0");
    assert_eq!(named["sources"]["metrics"]["status"], "available");
    assert_eq!(refused["operation_kinds"], unread("too_large"));
    assert_eq!(
        refused["projects"],
        json!({"found": [], "more": false, "reasons": ["too_large"]})
    );
    assert_eq!(refused["sources"]["metrics"]["status"], "unavailable");
    assert_eq!(refused["series"][0]["current"]["value"], Value::Null);
}

/// What a newer agent adds to its answer: one Project, or some kinds of Operations.
fn added_project(id: i64) -> String {
    let both = one_in_both();
    let project = json!({"id": id, "completed_tasks": both, "succeeded_deploys": both});
    let projects = json!({"found": [project], "more": false, "reasons": []});
    format!("\"projects\":{projects},")
}

fn added_kinds(count: usize) -> String {
    let both = one_in_both();
    let found = (0..count).map(|at| {
        json!({"kind": format!("synthetic.{at}"), "finished": both, "failed": both, "p50": both, "p95": both})
    });
    let found: Vec<_> = found.collect();
    let kinds = json!({"found": found, "more": false, "mean": both, "reasons": []});
    format!("\"operation_kinds\":{kinds},")
}

fn one_in_both() -> Value {
    let count = json!({"value": 1.0, "coverage": "complete", "reasons": []});
    json!({"current": count, "previous": count, "change": {"difference": 0.0, "ratio": 0.0}})
}

/// What the Hub shows of `recorded`, the literal answer of an older agent about a fleet with three machines, and then of the same
/// answer with each of `lists` in it. All that the agent sent has to be in the first one.
async fn older_answers(
    app: &Application,
    recorded: &'static str,
    lists: [String; 2],
) -> [Value; 3] {
    use orbit_bus_proto::fleet;

    seed_metrics_node(app).await;
    db::sql(
        "INSERT INTO metrics_stack (id, node, domain, deployment, readiness)
         VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'synthetic', 'ready')",
    )
    .unwrap()
    .bind(NODE)
    .statement()
    .await
    .unwrap();
    add_project(7, "Shop", NODE).await;
    let state = (*state(app).await).clone();
    let bus = crate::live_bus::LiveBus::serving(&state).await;
    let agent = bus.join(&state, NODE).await;
    let subject = fleet::to_node(&crate::live_bus::identity(NODE).await, fleet::RPC);
    let list = Arc::new(Mutex::new(String::new()));
    let added = Arc::clone(&list);
    let serving = agent.serve_calls(&subject, move |request| {
        let added = added.lock().unwrap().clone();
        async move {
            let request: rpc::Request = serde_json::from_slice(&request.payload).unwrap();
            // The machines of the recorded answer are those of this fleet. Nothing else is changed.
            let machines = request.params["reach"]["machines"].as_array().unwrap();
            let mut sent = recorded.to_owned();
            for (at, machine) in machines.iter().enumerate() {
                let recorded = uuid::Uuid::from_u128(at as u128 + 1).to_string();
                assert!(sent.contains(&recorded));
                sent = sent.replace(&recorded, machine["id"].as_str().unwrap());
            }
            sent = sent.replacen('{', &format!("{{{added}"), 1);
            Ok(format!("{{\"ok\":{sent}}}").into_bytes().into())
        }
    });
    let _serving = serving.await.unwrap();

    let host = app.resolve::<dyn Host>().await;
    let caller = crate::access::caller(SERVING_IP.into())
        .await
        .unwrap()
        .unwrap();
    let show = async || {
        let now = "2026-12-30T10:00:00Z".parse().unwrap();
        let period = dashboard::Period::Day;
        let read = crate::api::insights::read(&state, &*host, &caller, period, now).await;
        let shown = serde_json::to_value(read.unwrap()).unwrap();
        crate::api::insights::tests::assert_documented(&shown);
        shown
    };
    let shown = show().await;
    let sent: Value = serde_json::from_str(recorded).unwrap();
    let values = |buckets: &Value, field: &str| -> Vec<Value> {
        let buckets = buckets[field].as_array().unwrap().iter();
        buckets.map(|one| one["value"].clone()).collect()
    };
    let assert_kept = |shown: &Value, sent: &Value| {
        for field in ["metric", "group", "change"] {
            assert_eq!(shown[field], sent[field]);
        }
        for (window, buckets) in [("current", "buckets"), ("previous", "earlier")] {
            for field in ["value", "coverage", "reasons"] {
                assert_eq!(
                    shown[window][field], sent[window][field],
                    "{}",
                    sent["metric"]
                );
            }
            assert!(shown[window]["value"].is_number());
            assert_eq!(shown[window]["values"], json!(values(sent, buckets)));
        }
    };
    let pairs = |field: &str| {
        let (shown, sent) = (&shown[field], &sent[field]);
        let (shown, sent) = (shown.as_array().unwrap(), sent.as_array().unwrap());
        assert_eq!(shown.len(), sent.len(), "{field}");
        Iterator::zip(shown.clone().into_iter(), sent.clone()).collect::<Vec<_>>()
    };
    assert_eq!(pairs("series").len(), 20);
    for (shown, sent) in pairs("series") {
        assert_kept(&shown, &sent);
    }
    assert_eq!(shown["models"], sent["models"]);
    assert_eq!(pairs("machines").len(), 3);
    for (at, (machine, sent)) in pairs("machines").iter().enumerate() {
        assert_eq!(machine["observed_at"], sent["newest_scrape"]);
        for series in ["cpu", "memory"] {
            assert_kept(&machine[series], &sent[series]);
        }
        let disk = &shown["now"]["disks"][at];
        assert_eq!(disk["fullest"], sent["disk"]["fullest"]);
    }
    let mut with = Vec::new();
    for added in lists {
        *list.lock().unwrap() = added;
        with.push(show().await);
    }
    agent.close().await;
    let [first, second] = with.try_into().unwrap();
    [shown, first, second]
}

async fn operation_count() -> i64 {
    let count = db::sql("SELECT count(*) FROM operations").unwrap();
    count.scalar::<i64>().await.unwrap().unwrap()
}

/// The Operation `response` accepted. Any other answer panics at the caller with its status and body.
#[track_caller]
fn accepted(response: &TestResponse) -> Value {
    response.assert_status(202);
    response.json()["data"].clone()
}

async fn outcome(app: &Application, body: &Value, kind: &str) -> OperationStatus {
    let host = app.resolve::<dyn Host>().await;
    let id = body["id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an Operation, got {body}"))
        .parse()
        .unwrap();
    let operation = host
        .wait_operation(id, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(operation.kind, kind);
    operation.status
}

async fn settled(app: &Application, body: &Value, kind: &str) {
    let status = outcome(app, body, kind).await;
    let operation = db::get_operation(body["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        status,
        OperationStatus::Succeeded,
        "{} {:?}: {:?}",
        operation.kind,
        operation.error_code,
        operation.error,
    );
}

async fn seed_metrics_node(app: &Application) {
    seed_node(app, NODE, NODE_IP).await;
    app.post("/api/v1/extensions/metrics/enable")
        .await
        .assert_ok();
}

async fn seed_node(app: &Application, node: &str, ip: Ipv4Addr) {
    let now = Utc::now();
    let role = if node == EXPORTER {
        "app-dev"
    } else {
        "app-prod"
    };
    db::insert_node(node, "10.1.2.3", &[role.into()], now)
        .await
        .unwrap();
    db::set_role(node, role, "active", now).await.unwrap();
    db::access::set_address(node, Some(&ip.to_string()))
        .await
        .unwrap();
    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    let seal_key = agent.seal_key(node);
    db::record_seal_key(node, &seal_key).await.unwrap();
    crate::presence::test_heartbeat(node, now).await.unwrap();
    reports(&state, node, orbit_proto::CAPABILITIES);
}

/// The agent of `node` says what it can do.
fn reports(state: &AppState, node: &str, capabilities: &[&str]) {
    let known = orbit_proto::state::KnownRoles {
        capabilities: capabilities.iter().map(ToString::to_string).collect(),
        ..Default::default()
    };
    state.node_states.record_known_roles(node, known);
}

#[laravel::test(app = testing)]
async fn metrics_deploys_discovers_and_tears_down_through_core_operations(app: Application) {
    let grafana = Grafana::start(&app, true).await;
    for (method, path) in [
        (Method::POST, METRICS),
        (Method::DELETE, METRICS),
        (Method::GET, DISCOVERY),
        (Method::GET, COUNTERS),
        (Method::GET, BUS),
        (Method::GET, CREDENTIALS),
        (Method::POST, RESET),
        (Method::GET, AUTHORIZE),
        (Method::GET, METRICS_STATUS),
        (Method::PUT, EXPORTERS),
        (Method::DELETE, EXPORTERS),
    ] {
        app.request(method, path)
            .await
            .assert_status(409)
            .assert_json_path("error.code", "extension.disabled");
    }
    let input = json!({"node": NODE});
    let disabled = tool(&app, "metrics-enable", input.clone()).await;
    assert_eq!(disabled["error"]["code"], "extension.disabled");

    seed_metrics_node(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    app.post("/api/v1/routes")
        .json(
            json!({"domain": "metrics.orbit", "node": NODE, "upstream": "http://127.0.0.1:13000"}),
        )
        .await
        .assert_status(409)
        .assert_json_path("error.code", "route.domain_conflict");
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([]));

    let enable = |body: Value| {
        app.post(METRICS)
            .header("Idempotency-Key", "deploy")
            .json(body)
    };
    let first = enable(input.clone()).await;
    first.assert_status(202);
    let started = first.json();
    settled(&app, &started["data"], "metrics.enable").await;
    let replay = enable(input.clone()).await;
    replay.assert_status(202);
    assert_eq!(replay.json()["data"]["id"], started["data"]["id"]);
    enable(json!({"node": "another"}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "operation.idempotency_conflict");

    let runs = agent.runs();
    let kinds: Vec<_> = runs.iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            action::PROCESS_CREATE,
            action::PROCESS_CREATE,
            action::ROUTE_CADDY_CONVERGE
        ]
    );
    assert!(runs.iter().all(|run| run.node == NODE));
    assert_eq!(runs[0].params["runtime"], "docker");
    assert_eq!(runs[0].params["startup"]["host_network"], true);
    assert_eq!(
        runs[0].params["startup"]["command"][2],
        "--storage.tsdb.retention.time=32d"
    );
    assert_eq!(
        runs[0].params["startup"]["command"][3],
        "--storage.tsdb.retention.size=20GB"
    );
    let files = runs[1].params["startup"]["files"].as_object().unwrap();
    assert_eq!(files.len(), 5);
    assert!(files.contains_key("/etc/grafana/provisioning/dashboards/orbit-sites.json"));
    assert_eq!(runs[2].params["sites"][0]["domain"], "metrics.orbit");
    assert_eq!(
        runs[2].params["sites"][0]["upstream"],
        "http://127.0.0.1:13000"
    );
    let row = db::sql("SELECT password FROM metrics_credentials")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    let password = row.try_get::<Encrypted<String>>(0).unwrap().into_inner();
    assert!(
        runs[1].params["environment"]
            .get("GF_SECURITY_ADMIN_PASSWORD")
            .is_none()
    );
    assert_eq!(grafana.password(), password);
    assert_eq!(
        runs[2].params["sites"][0]["authorization"],
        json!({"hub": "10.44.0.7:8080", "path": AUTHORIZE})
    );
    assert_operations_hold_none_of(&[&password]).await;

    app.get(DISCOVERY).await.assert_forbidden();
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_ok()
        .assert_header("cache-control", "no-store")
        .assert_exact_json(json!([
            {"targets": ["127.0.0.1:19090"], "labels": {"job": "prometheus", "node": NODE}},
            {"targets": ["127.0.0.1:13000"], "labels": {"job": "grafana", "node": NODE}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "task-insights", "__metrics_path__": TASK_INSIGHTS}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "event-counters", "__metrics_path__": COUNTERS}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "bus", "__metrics_path__": BUS}}
        ]));

    // The node Metrics runs on reads the discovered counters, and no other node without Hub access does.
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    app.get(COUNTERS)
        .with_ip(EXPORTER_IP)
        .await
        .assert_forbidden()
        .assert_json_path("error.code", "metrics.scraper_required");
    // The same holds for the rolling task metrics, which are empty while Tasks is off.
    app.get(TASK_INSIGHTS)
        .with_ip(EXPORTER_IP)
        .await
        .assert_forbidden()
        .assert_json_path("error.code", "metrics.scraper_required");
    let rolling = app.get(TASK_INSIGHTS).with_ip(NODE_IP).await;
    assert_eq!(rolling.assert_ok().text(), "");
    // And for the message bus. This Hub is on none, which a scrape tells and does not refuse.
    app.get(BUS)
        .with_ip(EXPORTER_IP)
        .await
        .assert_forbidden()
        .assert_json_path("error.code", "metrics.scraper_required");
    assert_bus_is_silent(&scrape_bus(&app, NODE_IP).await, false);
    // Prometheus alone reads these, so they are no tools. One that an agent may call shows that the list is whole.
    let listed = app
        .post("/mcp")
        .json(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": {}}))
        .await
        .json();
    let tools: BTreeSet<_> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(tools.contains("metrics-status"));
    for name in ["metrics-bus", "metrics-counters", "metrics-discovery"] {
        assert!(!tools.contains(name), "{name}");
    }
    let scraped = app.get(COUNTERS).with_ip(NODE_IP).await;
    scraped
        .assert_ok()
        .assert_header("content-type", "text/plain; version=0.0.4; charset=utf-8");
    let scraped = scraped.text();
    let enabled = r#"kind="metrics.enable",node=""#;
    assert!(
        scraped
            .lines()
            .any(|line| line.starts_with("orbit_operations_total{epoch=")
                && line.contains(enabled)
                && line.ends_with(r#",status="succeeded"} 1"#)),
        "{scraped}"
    );
    assert_dashboard_stays_in_scope(&app).await;
    assert_dashboard_keeps_what_a_late_source_leaves(&app).await;

    let id = runs[1].params["process_id"].as_i64().unwrap();
    db::processes::set_state(id, "active", Some("stopped"), Some("exited"), Utc::now())
        .await
        .unwrap();
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([
            {"targets": ["127.0.0.1:19090"], "labels": {"job": "prometheus", "node": NODE}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "task-insights", "__metrics_path__": TASK_INSIGHTS}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "event-counters", "__metrics_path__": COUNTERS}},
            {"targets": ["10.44.0.7:8080"], "labels": {"job": "bus", "__metrics_path__": BUS}}
        ]));

    let started = tool(&app, "metrics-disable", json!({})).await;
    settled(&app, &started["operation"], "metrics.disable").await;
    let mut runs = agent.runs();
    runs.retain(|run| run.kind != rpc::kind::METRICS_DASHBOARD);
    let kinds: Vec<_> = runs[3..].iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            action::ROUTE_CADDY_CONVERGE,
            action::PROCESS_DESTROY,
            action::PROCESS_DESTROY,
            rpc::kind::METRICS_TASK_FACTS
        ]
    );
    assert_eq!(runs[3].params["sites"], json!([]));
    // Last, the node deletes its copy of the task facts. One that does not answer that keeps nobody from leaving.
    assert_eq!(runs[6].params, json!("forget"));
    app.get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .assert_exact_json(json!([]));
    assert!(
        db::routes::by_domain("metrics.orbit")
            .await
            .unwrap()
            .is_none()
    );
    assert!(db::processes::get_process(id).await.unwrap().is_none());

    // A new Grafana volume takes the retained password before the Route admits operators.
    *grafana.login.lock().unwrap() = "admin".to_owned();
    let redeploy = tool(&app, "metrics-enable", input).await;
    settled(&app, &redeploy["operation"], "metrics.enable").await;
    assert_eq!(grafana.password(), password);
    let before = agent.runs().len();
    db::sql("UPDATE metrics_stack SET readiness = 'replace_grafana'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let upgraded = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &upgraded["operation"], "metrics.enable").await;
    let runs = agent.runs();
    let upgrade_kinds: Vec<_> = runs[before..].iter().map(|run| run.kind.as_str()).collect();
    assert_eq!(
        upgrade_kinds,
        [
            action::ROUTE_CADDY_CONVERGE,
            action::PROCESS_DESTROY,
            action::PROCESS_CREATE
        ]
    );
    assert!(
        runs[before + 2].params["environment"]
            .get("GF_SECURITY_ADMIN_PASSWORD")
            .is_none()
    );
    assert_eq!(grafana.password(), password);
    let response = app
        .request(Method::DELETE, METRICS)
        .header("Idempotency-Key", "teardown")
        .await;
    settled(&app, &accepted(&response), "metrics.disable").await;
    let replay = app
        .request(Method::DELETE, METRICS)
        .header("Idempotency-Key", "teardown")
        .await;
    assert_eq!(replay.json()["data"]["id"], response.json()["data"]["id"]);
}

fn testing_exporters() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let cadvisor_starts = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| {
            let cadvisor = params["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("metrics-cadvisor-"));
            match kind {
                action::PROCESS_CREATE => {
                    if cadvisor {
                        cadvisor_starts.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(json!({"state": "running"}))
                }
                rpc::kind::DOCKER_PROCESS_STATE
                    if cadvisor && cadvisor_starts.load(Ordering::Relaxed) == 1 =>
                {
                    // The initial container stops on the node without a Hub Process action.
                    Ok(json!("exited"))
                }
                rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
                _ => Ok(json!({})),
            }
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = testing_exporters)]
async fn metrics_exporters_reconcile_discovery_and_report_live_docker_state(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    app.get(METRICS_STATUS).await.assert_exact_json(json!({
        "data": {"enabled": false, "node": null, "url": null, "prometheus": "missing", "grafana": "missing", "exporters": []}
    }));

    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (42, 'Site', 'site', 'site', 'laravel', 'public', ?1, ?1)",
    )
    .unwrap()
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    db::sql("INSERT INTO instances (id, project_id, node, name, status, address, created_at, updated_at)
             VALUES (57, 42, (SELECT id FROM nodes WHERE name = ?1), 'default', 'active', '10.253.0.8', ?2, ?2)")
        .unwrap().bind(EXPORTER).bind(db::ts(Utc::now())).statement().await.unwrap();
    let discover = || app.get(DISCOVERY).with_ip(NODE_IP);
    let before = discover().await.json();
    assert_eq!(before.as_array().unwrap().len(), 5);
    app.get(TASK_INSIGHTS)
        .with_ip(EXPORTER_IP)
        .await
        .assert_forbidden();
    let response = app.get(TASK_INSIGHTS).with_ip(NODE_IP).await;
    response
        .assert_ok()
        .assert_header("content-type", "text/plain; version=0.0.4; charset=utf-8");
    assert_eq!(response.text(), "");

    let put = || {
        app.request(Method::PUT, EXPORTERS)
            .header("Idempotency-Key", "select-node")
    };
    let first = put().json(json!({"mode": "docker"})).await;
    first.assert_status(202);
    let enable = first.json();
    settled(&app, &enable["data"], "metrics.exporter_enable").await;
    assert_eq!(
        put().json(json!({"mode": "docker"})).await.json()["data"]["id"],
        enable["data"]["id"]
    );
    app.request(Method::PUT, "/api/v1/metrics/exporters/services")
        .header("Idempotency-Key", "select-node")
        .await
        .assert_status(409)
        .assert_json_path("error.code", "operation.idempotency_conflict");

    let creates: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|run| run.node == EXPORTER && run.kind == action::PROCESS_CREATE)
        .collect();
    assert_eq!(creates.len(), 2);
    assert_eq!(
        creates[0].params["startup"]["host_inspection"],
        "filesystem"
    );
    assert_eq!(
        creates[0].params["startup"]["command"][1],
        "--web.listen-address=10.44.0.11:19100"
    );
    assert!(
        creates[0].params["startup"]
            .get("healthcheck_command")
            .is_none()
    );
    assert_eq!(creates[1].params["startup"]["host_inspection"], "cgroups");
    assert_eq!(
        creates[1].params["startup"]["command"][0],
        "--listen_ip=10.44.0.11"
    );
    assert_eq!(
        creates[1].params["startup"]["healthcheck_command"],
        json!([
            "wget",
            "-q",
            "-O",
            "/dev/null",
            "http://10.44.0.11:19102/healthz"
        ])
    );
    let process = creates[0].params["process_id"].as_i64().unwrap();
    app.request(Method::PATCH, format!("/api/v1/processes/{process}"))
        .json(json!({"image": format!("repo/image@sha256:{}", "a".repeat(64))}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "process.extension_managed");

    let first_status = tool(&app, "metrics-status", json!({})).await;
    assert_eq!(
        first_status["data"]["exporters"],
        json!([
            {"node": EXPORTER, "enabled": true, "online": true, "mode": "docker", "port": 19100, "node_exporter": "running", "cadvisor": "stopped"}
        ])
    );
    let repair = tool(
        &app,
        "metrics-exporter-enable",
        json!({"node": EXPORTER, "mode": "docker"}),
    )
    .await;
    settled(&app, &repair["operation"], "metrics.exporter_enable").await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.prometheus", "running")
        .assert_json_path("data.grafana", "running")
        .assert_json_path("data.exporters.0.cadvisor", "running");

    let mut groups = before.as_array().unwrap().clone();
    groups.extend([
        json!({"targets": ["10.44.0.11:19100"], "labels": {"job": "node_exporter", "node": EXPORTER}}),
        json!({"targets": ["10.44.0.11:19102"], "labels": {"job": "cadvisor", "node": EXPORTER, "__orbit_reads_instances": "true"}}),
    ]);
    discover().await.assert_exact_json(json!(groups));
    let delete = || {
        app.request(Method::DELETE, EXPORTERS)
            .header("Idempotency-Key", "deselect-node")
    };
    let first = delete().await;
    first.assert_status(202);
    let disable = first.json();
    settled(&app, &disable["data"], "metrics.exporter_disable").await;
    assert_eq!(delete().await.json()["data"]["id"], disable["data"]["id"]);
    discover().await.assert_exact_json(before);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node", EXPORTER)
        .assert_json_path("data.exporters.0.mode", "docker")
        .assert_json_path("data.exporters.0.enabled", false)
        .assert_json_path("data.exporters.0.node_exporter", "missing")
        .assert_json_path("data.exporters.0.cadvisor", "missing");
    let repeat = tool(&app, "metrics-exporter-disable", json!({"node": EXPORTER})).await;
    settled(&app, &repeat["operation"], "metrics.exporter_disable").await;
    assert!(
        db::processes::list_processes(&db::processes::Owner::Node(EXPORTER.into()), None, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn start_exporter(content_type: &'static str) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new().route(
        "/metrics",
        get(move || async move { ([(header::CONTENT_TYPE, content_type)], METRICS_TEXT) }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (port, server)
}

async fn assert_exporter_probe_failed(app: &Application, operation: &Value) {
    assert_eq!(
        outcome(app, operation, "metrics.exporter_enable").await,
        OperationStatus::Failed
    );
    let operation = db::get_operation(operation["id"].as_str().unwrap().parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        operation.error_code.as_deref(),
        Some("metrics.exporter_not_running")
    );
}

#[laravel::test(app = testing_exporters)]
async fn metrics_discovers_an_offline_agentless_exporter_and_checks_its_endpoint(app: Application) {
    const MINI: &str = "/api/v1/metrics/exporters/mini";
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    db::access::insert_operator_node("mini", "127.0.0.1", "macos", Utc::now())
        .await
        .unwrap();
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let discover = || app.get(DISCOVERY).with_ip(NODE_IP);
    let baseline = discover().await.json();
    let put = || app.request(Method::PUT, MINI);

    put()
        .await
        .assert_status(409)
        .assert_json_path("error.code", "metrics.node_unavailable");
    for body in [
        json!({"unexpected": true}),
        json!({"mode": "external", "port": 0}),
        json!({"mode": "docker", "port": 9100}),
        json!({"port": 19101}),
    ] {
        put()
            .json(body)
            .await
            .assert_status(422)
            .assert_json_path("error.code", "validation.failed");
    }

    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let input = json!({"mode": "external", "port": port});
    let enabled = put().json(input.clone()).await;
    settled(&app, &accepted(&enabled), "metrics.exporter_enable").await;
    let mut groups = baseline.as_array().unwrap().clone();
    groups.push(json!({
        "targets": [format!("127.0.0.1:{port}")],
        "labels": {"job": "node_exporter", "node": "mini"}
    }));
    discover().await.assert_exact_json(json!(groups));
    app.get(METRICS_STATUS).await.assert_json_path(
        "data.exporters",
        json!([{
            "node": "mini", "enabled": true, "online": false, "mode": "external",
            "port": port, "node_exporter": "running", "cadvisor": "missing"
        }]),
    );

    db::access::set_address("mini", Some("127.0.0.2"))
        .await
        .unwrap();
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "unknown");
    discover().await.assert_exact_json(baseline.clone());
    db::access::set_address("mini", Some("127.0.0.1"))
        .await
        .unwrap();

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "stopped");
    let retry = put().json(input.clone()).await;
    assert_exporter_probe_failed(&app, &accepted(&retry)).await;
    discover().await.assert_exact_json(json!(groups));

    let deleted = app.request(Method::DELETE, MINI).await;
    settled(&app, &accepted(&deleted), "metrics.exporter_disable").await;
    discover().await.assert_exact_json(baseline);
    let retry = put().json(input).await;
    assert_exporter_probe_failed(&app, &accepted(&retry)).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node", "mini")
        .assert_json_path("data.exporters.0.mode", "external")
        .assert_json_path("data.exporters.0.enabled", false)
        .assert_json_path("data.exporters.0.node_exporter", "missing");
}

/// Gives `node` strict access, and its first report.
async fn strict_node(state: &AppState, node: &str) {
    use orbit_hub_core::firewall::fake;

    let agent = state.bus.agent().unwrap();
    agent.keep_firewall(node, fake::Node::default());
    fake::announce_strict(state, node).await;
    let report = fake::report(state, node);
    assert!(state.node_states.record(report, Utc::now()));
}

/// The names of the exposures `EXPORTER` holds for Metrics, with who may use each one.
fn metrics_exposures(agent: &Agent) -> Vec<(String, Vec<String>)> {
    metrics_exposures_on(agent, EXPORTER)
}

fn metrics_exposures_on(agent: &Agent, node: &str) -> Vec<(String, Vec<String>)> {
    let held = agent.firewall(node, |f| f.held.clone()).unwrap();
    let ours = held.exposures.iter().filter(|e| {
        ["node-exporter", "cadvisor", "caddy-metrics"]
            .iter()
            .any(|service| e.name.starts_with(service))
    });
    ours.map(|e| {
        let orbit_proto::firewall::exposure::Source::Set(set) = &e.source else {
            panic!("{} admits everyone", e.name)
        };
        let set = held.source_sets[set].iter();
        (e.name.clone(), set.map(ToString::to_string).collect())
    })
    .collect()
}

fn failing_exporters() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let starts = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| {
            let exporter = params["name"].as_str().is_some_and(|name| {
                name.starts_with("metrics-node-exporter-") || name.starts_with("metrics-cadvisor-")
            });
            match kind {
                action::PROCESS_CREATE
                    if exporter && starts.fetch_add(1, Ordering::Relaxed) == 0 =>
                {
                    Err(orbit_proto::ActionError::coded(
                        "docker.pull_failed",
                        "no such image",
                    ))
                }
                action::PROCESS_CREATE => Ok(json!({"state": "running"})),
                rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
                _ => Ok(json!({})),
            }
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Docker exporters count once both run. A first image that does not come leaves neither declared, and a later failure
/// takes nothing from an enrollment that works.
#[laravel::test(app = failing_exporters)]
async fn a_failed_docker_enrollment_declares_no_exporter(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    let put = || {
        let docker = json!({"mode": "docker"});
        app.request(Method::PUT, EXPORTERS).json(docker)
    };
    let declared = async || {
        refresh(&state).await;
        let exposures = metrics_exposures(agent).into_iter();
        exposures.map(|(name, _)| name).collect::<Vec<_>>()
    };
    let failed = accepted(&put().await);
    let failed = outcome(&app, &failed, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    assert_eq!(declared().await, Vec::<String>::new());
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", false);

    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
    let both = [
        "cadvisor-19102-tcp-wireguard",
        "node-exporter-19100-tcp-wireguard",
    ];
    assert_eq!(declared().await, both);
    // One deployment name throughout: the retry left no Process of the first try behind.
    let processes =
        "SELECT COUNT(DISTINCT name) FROM processes WHERE name LIKE 'metrics-node-exporter-%'";
    let names = db::sql(processes).unwrap().scalar::<i64>().await.unwrap();
    assert_eq!(names, Some(1));

    // Both sockets have to open before anything starts, also on a repeat. Its failure leaves what works.
    agent.firewall(EXPORTER, |f| f.fails = Some("firewall.apply_failed"));
    db::access::add_grant(NODE, crate::api::tests::SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let failed = accepted(&put().await);
    let failed = outcome(&app, &failed, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    agent.firewall(EXPORTER, |f| f.fails = None);
    assert_eq!(declared().await, both);
}

/// A strict node admits Prometheus and the Hub to its exporter before the Hub probes it, and only while Metrics is on.
#[laravel::test(app = testing_exporters)]
async fn metrics_exporter_enrolls_and_answers_on_a_strict_node(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    refresh(&state).await;
    assert_eq!(metrics_exposures(agent), []);

    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let input = json!({"mode": "external", "port": port});
    let put = || app.request(Method::PUT, EXPORTERS).json(input.clone());
    agent.firewall(EXPORTER, |f| f.fails = Some("firewall.apply_failed"));
    let refused = accepted(&put().await);
    let failed = outcome(&app, &refused, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = refused["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(db::held_paths::list().await.unwrap(), []);

    agent.firewall(EXPORTER, |f| f.fails = None);
    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
    let admitted = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let open = vec![(format!("node-exporter-{port}-tcp-wireguard"), admitted)];
    assert_eq!(metrics_exposures(agent), open);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running");
    // The exporter's own record keeps it open once the Operation ended.
    refresh(&state).await;
    assert_eq!(metrics_exposures(agent), open);
    let preview = format!("/api/v1/nodes/{EXPORTER}/firewall-access");
    let shown = app.get(preview).await.json();
    let mut exposures = shown["data"]["exposures"].as_array().unwrap().iter();
    let exporter = exposures.find(|e| e["name"] == open[0].0).unwrap();
    let reasons = json!([{"kind": "record", "name": "extension metrics"}]);
    assert_eq!(exporter["reasons"], reasons);
    let consumers = exporter["consumers"].as_array().unwrap().iter();
    let mut consumers: Vec<_> = consumers.map(|c| c["node"].as_str().unwrap()).collect();
    consumers.sort_unstable();
    let mut both = [NODE, SERVING_NODE];
    both.sort_unstable();
    assert_eq!(consumers, both);

    db::extensions::set("metrics", false).await.unwrap();
    refresh(&state).await;
    assert_eq!(metrics_exposures(agent), []);
    server.abort();
}

/// A container that publishes the exporter's port on another address leaves the listener on WireGuard to the node, so the node
/// itself has to let the Hub in, before and after. One that publishes it on WireGuard as well is reached through Docker.
#[laravel::test(app = testing_exporters)]
async fn a_publication_on_the_lan_leaves_an_exporter_to_the_host(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let publish = async |name: &str, address: &str| {
        let spec = json!({"image": "example.test/a:1", "ports": [format!("{address}:{port}:80")]});
        let process = db::processes::NewProcess {
            node: EXPORTER.into(),
            instance_id: None,
            project_process_id: None,
            name: name.into(),
            runtime: "docker".into(),
            spec: spec.as_object().unwrap().clone(),
            desired_state: "running".into(),
        };
        let process = db::processes::insert_process(&process, Utc::now()).await;
        process.unwrap().id
    };
    let lan = publish("panel", "192.168.6.40").await;
    let put = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "external", "port": port}))
        .await;
    settled(&app, &accepted(&put), "metrics.exporter_enable").await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let both = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let host = vec![(format!("node-exporter-{port}-tcp-wireguard"), both.clone())];
    let open = async || {
        refresh(&state).await;
        metrics_exposures(agent)
    };
    assert_eq!(open().await, host);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running");
    db::processes::delete_process(lan).await.unwrap();
    assert_eq!(open().await, host);
    publish("panel", "192.168.6.40").await;
    assert_eq!(open().await, host);
    publish("proxy", "0.0.0.0").await;
    let docker = format!("node-exporter-{port}-tcp-wireguard-docker");
    assert_eq!(open().await, [(docker, both)]);
    server.abort();
}

fn failing_cadvisor() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let pulls = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| {
            let name = params["name"].as_str().unwrap_or_default();
            match kind {
                action::PROCESS_CREATE
                    if name.starts_with("metrics-cadvisor-")
                        && pulls.fetch_add(1, Ordering::Relaxed) == 0 =>
                {
                    Err(orbit_proto::ActionError::coded(
                        "docker.pull_failed",
                        "no such image",
                    ))
                }
                action::PROCESS_CREATE => Ok(json!({"state": "running"})),
                rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
                rpc::kind::DOCKER_AVAILABLE => Ok(json!(true)),
                action::METRICS_EXPORTER_CONVERGE => Ok(json!({
                    "docker_available": true, "caddy_metrics_configured": false,
                })),
                action::METRICS_CADDY_CONFIGURE => Ok(json!({"caddy_metrics_configured": false})),
                _ => Ok(json!({})),
            }
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// The native exporter works and stays, and the port of a cAdvisor whose image never came does not open. The retry brings
/// it, and what then runs keeps its port when a later try fails.
#[laravel::test(app = failing_cadvisor)]
async fn a_cadvisor_that_never_started_opens_nothing(app: Application) {
    use orbit_hub_core::firewall::exposures::refresh;

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let put = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"port": port}))
    };
    let both = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let native = (format!("node-exporter-{port}-tcp-wireguard"), both.clone());
    let cadvisor = ("cadvisor-19102-tcp-wireguard".to_owned(), both);

    let failed = accepted(&put().await);
    let failed = outcome(&app, &failed, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    for restarted in [false, true] {
        if restarted {
            orbit_hub_core::operations::resume(&state, |_, _| None)
                .await
                .unwrap();
        }
        refresh(&state).await;
        assert_eq!(metrics_exposures(agent), std::slice::from_ref(&native));
    }
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running");

    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
    refresh(&state).await;
    let open = [cadvisor, native];
    assert_eq!(metrics_exposures(agent), open);
    // A later try that fails before it touches the container.
    agent.firewall(EXPORTER, |f| f.fails = Some("firewall.apply_failed"));
    db::access::add_grant(NODE, crate::api::tests::SERVING_NODE, Utc::now())
        .await
        .unwrap();
    let orders = |kind: &str| agent.runs().iter().filter(|run| run.kind == kind).count();
    let converged = orders(action::METRICS_EXPORTER_CONVERGE);
    let failed = accepted(&put().await);
    let failed = outcome(&app, &failed, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    // The order would have moved the native exporter that works.
    assert_eq!(orders(action::METRICS_EXPORTER_CONVERGE), converged);
    agent.firewall(EXPORTER, |f| f.fails = None);
    refresh(&state).await;
    assert_eq!(metrics_exposures(agent), open);

    // Nothing answers at an address that the node no longer has, and a disabled exporter opens nothing at all.
    let address = async |ip: &str| {
        db::sql("UPDATE nodes SET wireguard_ip = ?2 WHERE name = ?1")
            .unwrap()
            .bind(EXPORTER)
            .bind(ip)
            .update()
            .await
            .unwrap();
        refresh(&state).await;
    };
    address("10.44.0.77").await;
    assert_eq!(metrics_exposures(agent), []);
    address("127.0.0.1").await;
    assert_eq!(metrics_exposures(agent), open);

    // The native exporter serves until its Docker successor does.
    let docker = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "docker"}))
        .await;
    settled(&app, &accepted(&docker), "metrics.exporter_enable").await;
    let last = |kind: &str| agent.runs().iter().rposition(|run| run.kind == kind);
    assert!(last(action::PROCESS_CREATE) < last(action::METRICS_EXPORTER_REMOVE));
    refresh(&state).await;
    let names = metrics_exposures(agent).into_iter().map(|(name, _)| name);
    assert_eq!(
        names.collect::<Vec<_>>(),
        [
            "cadvisor-19102-tcp-wireguard",
            "node-exporter-19100-tcp-wireguard"
        ]
    );
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
    refresh(&state).await;
    assert_eq!(metrics_exposures(agent), []);
    server.abort();
}

/// Docker takes too long to answer.
const SILENT: &str = "silent";
/// The node is cut off from the Hub's probes once the order is done.
const CUT: &str = "cut";
/// The order is done, and its answer never arrives.
const LOST: &str = "order.expired";

/// A Linux node with Docker and Caddy, whose agent fails the `nth` order of a kind (from 1) with a code, for each of `failures`.
fn exporters_failing(failures: &'static [(&'static str, usize, &'static str)]) -> Application {
    failing_node(failures, None)
}

/// What runs on a node.
struct Machine {
    /// The port that the one native exporter unit listens on, whoever set it up. Zero while it is stopped.
    unit: AtomicU16,
    /// The port it listened on before Orbit took it over, and whether Orbit has it.
    before: AtomicU16,
    taken: AtomicBool,
    /// The port of the Docker node exporter. Zero while there is none.
    container: AtomicU16,
    /// Nothing on the node answers the Hub's probes.
    cut: AtomicBool,
}

impl Machine {
    const fn new() -> Self {
        Self {
            unit: AtomicU16::new(0),
            before: AtomicU16::new(0),
            taken: AtomicBool::new(false),
            container: AtomicU16::new(0),
            cut: AtomicBool::new(false),
        }
    }

    /// The converge order: it moves the unit to `port`.
    fn take(&self, port: u16) {
        let port = self.unit.swap(port, Ordering::Relaxed);
        if !self.taken.swap(true, Ordering::Relaxed) {
            self.before.store(port, Ordering::Relaxed);
        }
    }

    /// The removal order: it stops a unit that Orbit took, or gives it back as it was. Any other one is none of its business.
    fn remove(&self, give_back: bool) {
        if self.taken.swap(false, Ordering::Relaxed) {
            let before = self.before.load(Ordering::Relaxed);
            let port = if give_back { before } else { 0 };
            self.unit.store(port, Ordering::Relaxed);
        }
    }
}

/// [`exporters_failing`], where the orders change `machine`.
fn failing_node(
    failures: &'static [(&'static str, usize, &'static str)],
    machine: Option<&'static Machine>,
) -> Application {
    crate::app::testing_mcp_with(move |state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let sent = Mutex::new(std::collections::HashMap::<String, usize>::new());
        let containers = Mutex::new(std::collections::HashSet::<String>::new());
        let agent = Agent::new(move |kind, params| {
            let nth = {
                let mut sent = sent.lock().unwrap();
                let nth = sent.entry(kind.to_owned()).or_default();
                *nth += 1;
                *nth
            };
            let failure = failures.iter().find(|f| (f.0, f.1) == (kind, nth));
            let name = params["name"].as_str().unwrap_or_default().to_owned();
            if failure.is_none_or(|(_, _, code)| *code == LOST) {
                let mut containers = containers.lock().unwrap();
                match kind {
                    action::PROCESS_CREATE => drop(containers.insert(name.clone())),
                    action::PROCESS_DESTROY => drop(containers.remove(&name)),
                    _ => {}
                }
            }
            if let Some((_, _, code)) = failure {
                match (*code, machine) {
                    (SILENT, _) => return Ok(json!(false)),
                    // The order succeeds, and then nothing answers any more.
                    (CUT, Some(machine)) => {
                        machine.cut.store(true, Ordering::Relaxed);
                        machine.take(params["port"].as_u64().unwrap().try_into().unwrap());
                        return Ok(
                            json!({"docker_available": true, "caddy_metrics_configured": false}),
                        );
                    }
                    _ => {}
                }
                return Err(orbit_proto::ActionError::coded(*code, "synthetic failure"));
            }
            // As the agent does: Docker answers here, and the order says that it does not.
            if params["without_docker"] == true {
                return Err(orbit_proto::ActionError::coded(
                    "metrics.docker_answers",
                    "nothing changed",
                ));
            }
            if let Some(machine) = machine {
                let docker = params["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("metrics-node-exporter-"));
                match kind {
                    action::PROCESS_CREATE if docker => {
                        machine.container.store(19100, Ordering::Relaxed);
                    }
                    action::PROCESS_DESTROY if docker => {
                        machine.container.store(0, Ordering::Relaxed);
                    }
                    action::METRICS_EXPORTER_CONVERGE => {
                        machine.take(params["port"].as_u64().unwrap().try_into().unwrap());
                    }
                    action::METRICS_EXPORTER_REMOVE => {
                        machine.remove(params["give_back"] == true);
                    }
                    _ => {}
                }
            }
            match kind {
                action::PROCESS_CREATE => Ok(json!({"state": "running"})),
                action::PROCESS_UPDATE => Ok(json!({"outcome": "applied", "state": "running"})),
                rpc::kind::DOCKER_PROCESS_STATE => {
                    let runs = containers.lock().unwrap().contains(&name);
                    Ok(json!(runs.then_some("running")))
                }
                rpc::kind::DOCKER_AVAILABLE => Ok(json!(true)),
                action::METRICS_EXPORTER_CONVERGE => Ok(json!({
                    "docker_available": true,
                    "caddy_metrics_configured": !params["caddy_metrics"].is_null(),
                })),
                action::METRICS_CADDY_CONFIGURE => Ok(json!({
                    "caddy_metrics_configured": !params["caddy_metrics"].is_null(),
                })),
                _ => Ok(json!({})),
            }
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// Metrics on `NODE`, and `EXPORTER` with strict access and no exporter yet.
async fn strict_fleet(app: &Application) -> Grafana {
    let grafana = Grafana::start(app, false).await;
    seed_metrics_node(app).await;
    seed_node(app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let stack = tool(app, "metrics-enable", json!({"node": NODE})).await;
    settled(app, &stack["operation"], "metrics.enable").await;
    strict_node(&*state(app).await, EXPORTER).await;
    grafana
}

/// What `EXPORTER` serves by the Hub's records, now and after a Hub restart: the exporters that Prometheus discovers, and with
/// them the ones that admit it and the Hub.
async fn serves(app: &Application, exporters: &[(&str, u16)]) {
    let state = state(app).await;
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    for restarted in [false, true] {
        if restarted {
            orbit_hub_core::operations::resume(&state, |_, _| None)
                .await
                .unwrap();
        }
        orbit_hub_core::firewall::exposures::refresh(&state).await;
        let both = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
        let mut open = metrics_exposures(state.bus.agent().unwrap());
        open.retain(|(name, _)| !name.starts_with("caddy-metrics"));
        let expected = exporters.iter().map(|(service, port)| {
            let name = format!("{service}-{port}-tcp-wireguard");
            (name, both.clone())
        });
        assert_eq!(open, expected.collect::<Vec<_>>(), "{restarted}");

        let groups = app.get(DISCOVERY).with_ip(NODE_IP).await.json();
        let groups = groups.as_array().unwrap().iter();
        let mut targets: Vec<_> = groups
            .filter(|group| group["labels"]["node"] == EXPORTER)
            .filter(|group| group["labels"]["job"] != "caddy")
            .map(|group| group["targets"][0].as_str().unwrap().to_owned())
            .collect();
        targets.sort_unstable();
        let expected = exporters
            .iter()
            .map(|(_, port)| format!("127.0.0.1:{port}"));
        let mut expected: Vec<_> = expected.collect();
        expected.sort_unstable();
        assert_eq!(targets, expected, "{restarted}");
    }
}

/// Whether the last order about the Caddy listener of `EXPORTER` set one.
async fn caddy_listener(app: &Application) -> Option<bool> {
    let state = state(app).await;
    let runs = state.bus.agent().unwrap().runs();
    let last = runs.iter().rev().find(|run| {
        [
            action::METRICS_CADDY_CONFIGURE,
            action::METRICS_EXPORTER_CONVERGE,
        ]
        .contains(&run.kind.as_str())
    });
    last.map(|run| !run.params["caddy_metrics"].is_null())
}

/// How many orders of `kind` the agents got.
async fn orders(app: &Application, kind: &str) -> usize {
    let state = state(app).await;
    let runs = state.bus.agent().unwrap().runs();
    runs.iter().filter(|run| run.kind == kind).count()
}

async fn refused_exporter(app: &Application, body: Value) -> db::Operation {
    let put = app.request(Method::PUT, EXPORTERS).json(body).await;
    let refused = accepted(&put);
    let failed = outcome(app, &refused, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = refused["id"].as_str().unwrap().parse().unwrap();
    db::get_operation(id).await.unwrap().unwrap()
}

async fn enrolled_exporter(app: &Application, body: Value) {
    let put = app.request(Method::PUT, EXPORTERS).json(body).await;
    settled(app, &accepted(&put), "metrics.exporter_enable").await;
}

/// The port that the node's one exporter unit listens on, whoever set it up. It belongs to the one test on [`moving_the_unit`].
static UNIT: Machine = Machine::new();

fn moving_the_unit() -> Application {
    failing_node(
        &[
            (rpc::kind::DOCKER_AVAILABLE, 1, SILENT),
            // The first two creates are the stack's.
            (action::PROCESS_CREATE, 3, "process.converge_failed"),
        ],
        Some(&UNIT),
    )
}

/// A port of the node that answers while the unit listens there.
async fn unit_port(machine: &'static Machine) -> (u16, JoinHandle<()>) {
    answering_at(machine, &machine.unit, 0).await
}

/// `port` of the node, or a free one, answers while what listens on it is `on` that port and the node is not cut off.
async fn answering_at(
    machine: &'static Machine,
    on: &'static AtomicU16,
    port: u16,
) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = move || async move {
        if on.load(Ordering::Relaxed) == port && !machine.cut.load(Ordering::Relaxed) {
            Ok(([(header::CONTENT_TYPE, "text/plain")], METRICS_TEXT))
        } else {
            Err(StatusCode::SERVICE_UNAVAILABLE)
        }
    };
    let router = Router::new().route("/metrics", get(answer));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (port, server)
}

/// The external exporter is the very unit that host mode moves to its own port, so all that can fail comes before that order.
#[laravel::test(app = moving_the_unit)]
async fn a_failed_switch_to_host_mode_keeps_the_exporter_that_works(app: Application) {
    use orbit_hub_core::firewall::paths;

    let _grafana = strict_fleet(&app).await;
    let (external, first) = unit_port(&UNIT).await;
    let (native, second) = unit_port(&UNIT).await;
    let (moved, third) = unit_port(&UNIT).await;
    UNIT.unit.store(external, Ordering::Relaxed);
    let keeps = async |mode: &str, exporters: &[(&str, u16)], port: u16| {
        serves(&app, exporters).await;
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", mode)
            .assert_json_path("data.exporters.0.port", port)
            .assert_json_path("data.exporters.0.node_exporter", "running");
    };
    enrolled_exporter(&app, json!({"mode": "external", "port": external})).await;
    let earlier = [("node-exporter", external)];
    keeps("external", &earlier, external).await;

    let hub = SERVING_IP.to_string();
    let deny = async || {
        let rule = db::firewall::NewRule {
            node: EXPORTER,
            action: "deny",
            port: "19102",
            protocol: "tcp",
            source: &hub,
            label: None,
        };
        let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
        db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
            .unwrap()
            .bind(deny)
            .statement()
            .await
            .unwrap();
        deny
    };
    let rule = deny().await;
    // Docker is silent when the Hub asks, and answers by the time of the order.
    let late = refused_exporter(&app, json!({"port": native})).await;
    assert!(late.error.unwrap().contains("nothing changed"));
    keeps("external", &earlier, external).await;
    let refused = refused_exporter(&app, json!({"port": native})).await;
    assert_eq!(refused.error_code.as_deref(), Some(paths::NOT_OPEN));
    keeps("external", &earlier, external).await;
    db::firewall::delete(rule).await.unwrap();
    // The port opens now, and the image does not come.
    refused_exporter(&app, json!({"port": native})).await;
    // Only the one that the agent refused.
    assert_eq!(orders(&app, action::METRICS_EXPORTER_CONVERGE).await, 1);
    keeps("external", &earlier, external).await;

    enrolled_exporter(&app, json!({"port": native})).await;
    let host = [("cadvisor", 19102), ("node-exporter", native)];
    keeps("host", &host, native).await;
    // To another port as well: the order that moves the native exporter comes after what can be refused.
    let rule = deny().await;
    let before = orders(&app, action::METRICS_EXPORTER_CONVERGE).await;
    let refused = refused_exporter(&app, json!({"port": moved})).await;
    assert_eq!(refused.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(
        orders(&app, action::METRICS_EXPORTER_CONVERGE).await,
        before
    );
    db::firewall::delete(rule).await.unwrap();
    keeps("host", &host, native).await;
    enrolled_exporter(&app, json!({"port": moved})).await;
    let host = [("cadvisor", 19102), ("node-exporter", moved)];
    keeps("host", &host, moved).await;
    for server in [first, second, third] {
        server.abort();
    }
}

fn failing_updates() -> Application {
    exporters_failing(&[
        // Docker does not answer before anything changed, as the agent says it.
        (action::PROCESS_UPDATE, 1, "process.invalid"),
        // Nobody knows what became of the container.
        (action::PROCESS_UPDATE, 2, "process.converge_failed"),
    ])
}

/// An update of cAdvisor that fails takes nothing from the container that ran before.
#[laravel::test(app = failing_updates)]
async fn a_failed_cadvisor_update_keeps_the_running_one(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = start_exporter("text/plain").await;
    enrolled_exporter(&app, json!({"port": port})).await;
    let host = [("cadvisor", 19102), ("node-exporter", port)];
    serves(&app, &host).await;

    let owner = db::processes::Owner::Node(EXPORTER.into());
    let cadvisor = async || {
        let processes = db::processes::list_processes(&owner, None, 10).await;
        let mut processes = processes.unwrap().into_iter();
        processes
            .find(|p| p.name.starts_with("metrics-cadvisor-"))
            .unwrap()
    };
    let made = cadvisor().await;
    let mut older = made.spec.clone();
    older["startup"]
        .as_object_mut()
        .unwrap()
        .remove("healthcheck_command");
    db::processes::set_spec(made.id, &older, Utc::now())
        .await
        .unwrap();
    for status in ["active", "failed"] {
        refused_exporter(&app, json!({"port": port})).await;
        let kept = cadvisor().await;
        assert_eq!(
            (kept.id, kept.status.as_str(), &kept.spec),
            (made.id, status, &older)
        );
        serves(&app, &host).await;
    }
    server.abort();
}

fn failing_removal() -> Application {
    exporters_failing(&[
        (
            action::METRICS_CADDY_CONFIGURE,
            1,
            "metrics.listener_unavailable",
        ),
        (action::METRICS_EXPORTER_REMOVE, 1, "systemd.stop_failed"),
        (action::METRICS_EXPORTER_REMOVE, 2, "systemd.stop_failed"),
    ])
}

/// The exporter on record serves whichever step of the switch from native to Docker fails, and a repeat finishes the removal.
#[laravel::test(app = failing_removal)]
async fn a_failed_switch_to_docker_leaves_an_exporter_that_serves(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = start_exporter("text/plain").await;
    enrolled_exporter(&app, json!({"port": port})).await;
    let host = [("cadvisor", 19102), ("node-exporter", port)];
    serves(&app, &host).await;
    let removals = async || orders(&app, action::METRICS_EXPORTER_REMOVE).await;

    // Caddy keeps its listener: both Docker Processes run, and the native exporter was not told to stop.
    let docker = || json!({"mode": "docker"});
    refused_exporter(&app, docker()).await;
    let running =
        "SELECT COUNT(*) FROM processes WHERE name LIKE 'metrics-%' AND runtime_status = 'running'
                   AND node = (SELECT id FROM nodes WHERE name = 'app-dev')";
    let running = db::sql(running).unwrap().scalar::<i64>().await.unwrap();
    assert_eq!((running, removals().await), (Some(2), 0));
    serves(&app, &host).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running");

    // The native exporter still answers when its removal fails, so it stays, and Caddy has its listener back.
    refused_exporter(&app, docker()).await;
    assert_eq!(removals().await, 1);
    serves(&app, &host).await;
    assert_eq!(caddy_listener(&app).await, Some(true));
    // It does not answer any more and does not come back: its successors, which run, are on record.
    server.abort();
    let _ = server.await;
    refused_exporter(&app, docker()).await;
    assert_eq!(removals().await, 2);
    let successors = [("cadvisor", 19102), ("node-exporter", 19100)];
    serves(&app, &successors).await;
    enrolled_exporter(&app, docker()).await;
    assert_eq!(removals().await, 3);
    serves(&app, &successors).await;
}

fn refusing_removals() -> Application {
    const REFUSED: &str = "action.unknown";
    exporters_failing(&[
        (action::METRICS_EXPORTER_REMOVE, 1, REFUSED),
        (action::METRICS_EXPORTER_REMOVE, 2, REFUSED),
        (action::METRICS_EXPORTER_REMOVE, 4, REFUSED),
        (action::METRICS_EXPORTER_REMOVE, 5, REFUSED),
    ])
}

/// Docker exporters alone leave no native one to remove. One that a failed switch left goes before anything else changes.
#[laravel::test(app = refusing_removals)]
async fn a_switch_from_docker_to_external_keeps_an_exporter_that_serves(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let removals = async || orders(&app, action::METRICS_EXPORTER_REMOVE).await;
    let (port, server) = start_exporter("text/plain").await;
    let (native, unit) = start_exporter("text/plain").await;
    let external = || json!({"mode": "external", "port": port});
    let docker = || json!({"mode": "docker"});
    let both = [("cadvisor", 19102), ("node-exporter", 19100)];
    enrolled_exporter(&app, docker()).await;
    enrolled_exporter(&app, docker()).await;
    serves(&app, &both).await;
    enrolled_exporter(&app, external()).await;
    assert_eq!(removals().await, 0);
    serves(&app, &[("node-exporter", port)]).await;
    let left =
        "SELECT COUNT(*) FROM processes WHERE node = (SELECT id FROM nodes WHERE name = 'app-dev')";
    let left = async || db::sql(left).unwrap().scalar::<i64>().await.unwrap();
    assert_eq!(left().await, Some(0));

    // The switch from native to Docker leaves the native exporter, and the next one cannot remove it either.
    enrolled_exporter(&app, json!({"port": native})).await;
    unit.abort();
    let _ = unit.await;
    refused_exporter(&app, docker()).await;
    serves(&app, &both).await;
    refused_exporter(&app, external()).await;
    assert_eq!((removals().await, left().await), (2, Some(2)));
    serves(&app, &both).await;
    enrolled_exporter(&app, external()).await;
    assert_eq!((removals().await, left().await), (3, Some(0)));
    serves(&app, &[("node-exporter", port)]).await;

    // From native to external: one that cannot be removed and still answers stays, with its cAdvisor.
    let (native, unit) = start_exporter("text/plain").await;
    enrolled_exporter(&app, json!({"port": native})).await;
    refused_exporter(&app, external()).await;
    assert_eq!(removals().await, 4);
    serves(&app, &[("cadvisor", 19102), ("node-exporter", native)]).await;
    // One that does not come back leaves the external one on record, and disabling finishes the removal.
    unit.abort();
    let _ = unit.await;
    refused_exporter(&app, external()).await;
    assert_eq!(removals().await, 5);
    serves(&app, &[("node-exporter", port)]).await;
    for _ in 0..2 {
        let disable = app.request(Method::DELETE, EXPORTERS).await;
        settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
        assert_eq!(removals().await, 6);
        serves(&app, &[]).await;
    }
    server.abort();
}

fn refusing_destroys() -> Application {
    const REFUSED: &str = "process.converge_failed";
    exporters_failing(&[
        (action::PROCESS_DESTROY, 1, REFUSED),
        (action::PROCESS_DESTROY, 3, REFUSED),
        (action::PROCESS_DESTROY, 6, REFUSED),
    ])
}

/// Docker exporters that a switch cannot remove still run, so they stay the ones on record.
#[laravel::test(app = refusing_destroys)]
async fn docker_exporters_that_cannot_be_removed_stay_enrolled(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = start_exporter("text/plain").await;
    let (native, unit) = start_exporter("text/plain").await;
    let external = || json!({"mode": "external", "port": port});
    let keeps = async |mode: &str, exporters: &[(&str, u16)]| {
        serves(&app, exporters).await;
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", mode);
    };
    let both = [("cadvisor", 19102), ("node-exporter", 19100)];
    enrolled_exporter(&app, json!({"mode": "docker"})).await;
    keeps("docker", &both).await;
    // The first removal fails, so nothing is gone.
    refused_exporter(&app, external()).await;
    keeps("docker", &both).await;
    // The node exporter is gone when the removal of cAdvisor fails, so it is made again.
    let creates = orders(&app, action::PROCESS_CREATE).await;
    refused_exporter(&app, external()).await;
    assert_eq!(orders(&app, action::PROCESS_CREATE).await, creates + 1);
    keeps("docker", &both).await;
    enrolled_exporter(&app, external()).await;
    keeps("external", &[("node-exporter", port)]).await;
    assert_eq!(orders(&app, action::METRICS_EXPORTER_REMOVE).await, 0);

    // The same on the way to host mode. The native exporter that was to take over goes when Docker mode is asked for again.
    enrolled_exporter(&app, json!({"mode": "docker"})).await;
    refused_exporter(&app, json!({"port": native})).await;
    keeps("docker", &both).await;
    enrolled_exporter(&app, json!({"mode": "docker"})).await;
    assert_eq!(orders(&app, action::METRICS_EXPORTER_REMOVE).await, 1);
    enrolled_exporter(&app, json!({"port": native})).await;
    keeps("host", &[("cadvisor", 19102), ("node-exporter", native)]).await;
    server.abort();
    unit.abort();
}

/// The Processes of `EXPORTER`, by the start of their name.
async fn processes() -> Vec<String> {
    let owner = db::processes::Owner::Node(EXPORTER.into());
    let processes = db::processes::list_processes(&owner, None, 10).await;
    let names = processes.unwrap().into_iter().map(|p| {
        assert_eq!(p.runtime_status.as_deref(), Some("running"));
        let (name, _) = p.name.rsplit_once('-').unwrap();
        name.to_owned()
    });
    let mut names: Vec<_> = names.collect();
    names.sort_unstable();
    names
}

static BUSY: Machine = Machine::new();

fn busy_caddy() -> Application {
    failing_node(
        &[
            (
                action::METRICS_CADDY_CONFIGURE,
                1,
                "metrics.listener_unavailable",
            ),
            (action::PROCESS_DESTROY, 1, "process.converge_failed"),
        ],
        Some(&BUSY),
    )
}

/// Nothing of a native exporter with cAdvisor and a Caddy listener goes while a step of the switch can still be refused.
#[laravel::test(app = busy_caddy)]
async fn a_failed_switch_to_external_keeps_native_cadvisor_and_caddy(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = start_exporter("text/plain").await;
    let (native, unit) = unit_port(&BUSY).await;
    let external = || json!({"mode": "external", "port": port});
    enrolled_exporter(&app, json!({"port": native})).await;
    let host = [("cadvisor", 19102), ("node-exporter", native)];
    let caddy = async || {
        let open = metrics_exposures(state(&app).await.bus.agent().unwrap());
        let mut caddy = open
            .into_iter()
            .filter(|(name, _)| name.starts_with("caddy-metrics"));
        caddy.next().map(|(_, readers)| readers)
    };
    let keeps = async || {
        serves(&app, &host).await;
        assert_eq!(caddy().await, Some(vec![NODE_IP.to_string()]));
        assert_eq!(caddy_listener(&app).await, Some(true));
        assert_eq!(processes().await, ["metrics-cadvisor"]);
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "host")
            .assert_json_path("data.exporters.0.node_exporter", "running")
            .assert_json_path("data.exporters.0.cadvisor", "running");
    };
    keeps().await;
    // Caddy refuses to clear its listener.
    refused_exporter(&app, external()).await;
    for kind in [action::PROCESS_DESTROY, action::METRICS_EXPORTER_REMOVE] {
        assert_eq!(orders(&app, kind).await, 0, "{kind}");
    }
    keeps().await;
    // The native exporter is removed when Docker refuses to remove cAdvisor, so it is set up again.
    refused_exporter(&app, external()).await;
    assert_eq!(orders(&app, action::METRICS_EXPORTER_REMOVE).await, 1);
    keeps().await;
    enrolled_exporter(&app, external()).await;
    serves(&app, &[("node-exporter", port)]).await;
    assert_eq!(caddy().await, None);
    assert_eq!(processes().await, Vec::<String>::new());
    assert_eq!(BUSY.unit.load(Ordering::Relaxed), 0);
    server.abort();
    unit.abort();
}

static LEFT: Machine = Machine::new();

fn leaving_docker_exporters() -> Application {
    failing_node(
        &[
            (
                action::METRICS_CADDY_CONFIGURE,
                1,
                "metrics.listener_unavailable",
            ),
            // The second one gives the native exporter its listener back.
            (
                action::METRICS_CADDY_CONFIGURE,
                3,
                "metrics.listener_unavailable",
            ),
        ],
        Some(&LEFT),
    )
}

/// A switch to Docker that failed leaves both its containers beside the native exporter. The next switch retires all three.
#[laravel::test(app = leaving_docker_exporters)]
async fn a_switch_to_external_retires_what_a_failed_switch_left(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = start_exporter("text/plain").await;
    let (native, unit) = unit_port(&LEFT).await;
    enrolled_exporter(&app, json!({"port": native})).await;
    let host = [("cadvisor", 19102), ("node-exporter", native)];
    let both = ["metrics-cadvisor", "metrics-node-exporter"];
    refused_exporter(&app, json!({"mode": "docker"})).await;
    serves(&app, &host).await;
    assert_eq!(processes().await, both);

    // What answers on 19100 is the container that the switch left, and 19102 is cAdvisor's: neither is an external exporter.
    let (_, container) = answering_at(&LEFT, &LEFT.container, 19100).await;
    for (port, code) in [
        (19100, "metrics.exporter_not_running"),
        (19102, "metrics.exporter_port_managed"),
        (native, "metrics.exporter_port_managed"),
    ] {
        let refused = refused_exporter(&app, json!({"mode": "external", "port": port})).await;
        assert_eq!(refused.error_code.as_deref(), Some(code), "{port}");
        serves(&app, &host).await;
        assert_eq!(processes().await, ["metrics-cadvisor"]);
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "host")
            .assert_json_path("data.exporters.0.node_exporter", "running")
            .assert_json_path("data.exporters.0.cadvisor", "running");
    }
    container.abort();
    refused_exporter(&app, json!({"mode": "docker"})).await;
    serves(&app, &host).await;
    assert_eq!(processes().await, both);

    enrolled_exporter(&app, json!({"mode": "external", "port": port})).await;
    assert_eq!(processes().await, Vec::<String>::new());
    let ids = async |kind: &str| {
        let runs = state(&app).await.bus.agent().unwrap().runs();
        let ours = runs
            .iter()
            .filter(|run| run.node == EXPORTER && run.kind == kind);
        let mut ids: Vec<_> = ours.map(|run| run.params["process_id"].as_i64()).collect();
        ids.sort_unstable();
        ids
    };
    let made = ids(action::PROCESS_CREATE).await;
    assert_eq!((made.len(), ids(action::PROCESS_DESTROY).await), (3, made));
    assert_eq!(orders(&app, action::METRICS_EXPORTER_REMOVE).await, 1);
    assert_eq!(LEFT.unit.load(Ordering::Relaxed), 0);
    serves(&app, &[("node-exporter", port)]).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "external")
        .assert_json_path("data.exporters.0.node_exporter", "running");
    server.abort();
    unit.abort();
}

fn failing_installs() -> Application {
    const FAILED: &str = "package.install_failed";
    exporters_failing(&[
        (action::METRICS_EXPORTER_CONVERGE, 1, FAILED),
        (action::METRICS_EXPORTER_CONVERGE, 2, FAILED),
        (action::METRICS_EXPORTER_REMOVE, 2, "node.offline"),
    ])
}

/// The order for the native exporter can fail half done, and its answer can be lost. The Docker exporters stay, and whatever that
/// order left goes at once, the Caddy listener as well, or when they are disabled.
#[laravel::test(app = failing_installs)]
async fn a_failed_native_install_leaves_nothing_behind_docker(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let removals = async || orders(&app, action::METRICS_EXPORTER_REMOVE).await;
    enrolled_exporter(&app, json!({"mode": "docker"})).await;
    let both = [("cadvisor", 19102), ("node-exporter", 19100)];
    serves(&app, &both).await;
    assert_eq!(removals().await, 0);
    for undone in 1..=2 {
        refused_exporter(&app, json!({"port": 9100})).await;
        assert_eq!(removals().await, undone);
        serves(&app, &both).await;
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "docker")
            .assert_json_path("data.exporters.0.node_exporter", "running");
    }
    let disable = app.request(Method::DELETE, METRICS).await;
    settled(&app, &accepted(&disable), "metrics.disable").await;
    // The second one could not be undone then.
    for _ in 0..2 {
        let disable = app.request(Method::DELETE, EXPORTERS).await;
        settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
        assert_eq!(removals().await, 3);
    }
    assert_eq!(processes().await, Vec::<String>::new());
}

fn failing_first_create() -> Application {
    exporters_failing(&[(action::PROCESS_CREATE, 1, "docker.pull_failed")])
}

/// A placement whose Prometheus never came reads nothing, so an exporter that enrolls opens to the Hub alone, whatever stops
/// that node. The next deployment opens it to Prometheus first.
#[laravel::test(app = failing_first_create)]
async fn a_placement_without_prometheus_reads_no_exporter(app: Application) {
    use orbit_hub_core::firewall::paths;

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let deploy = async || accepted(&app.post(METRICS).json(json!({"node": NODE})).await);
    let failed = outcome(&app, &deploy().await, "metrics.enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let placed = "SELECT COUNT(*) FROM metrics_stack JOIN nodes ON nodes.id = metrics_stack.node";
    let placed = db::sql(placed).unwrap().scalar::<i64>().await.unwrap();
    assert_eq!(placed, Some(1));

    let state = state(&app).await;
    strict_node(&state, EXPORTER).await;
    // It takes its first table before a rule comes to it.
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let scraper = NODE_IP.to_string();
    let rule = db::firewall::NewRule {
        node: EXPORTER,
        action: "deny",
        port: "1:65535",
        protocol: "tcp",
        source: &scraper,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    let agent = state.bus.agent().unwrap();
    // The table while the Hub probes: it was confirmed before.
    let probed = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = (state.bus.clone(), Arc::clone(&probed));
    let answer = move || async move {
        let open = metrics_exposures(seen.0.agent().unwrap());
        seen.1.lock().unwrap().push(open);
        ([(header::CONTENT_TYPE, "text/plain")], METRICS_TEXT)
    };
    let router = Router::new().route("/metrics", get(answer));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let name = format!("node-exporter-{port}-tcp-wireguard");
    let hub = vec![(name.clone(), vec![SERVING_IP.to_string()])];
    enrolled_exporter(&app, json!({"mode": "external", "port": port})).await;
    assert_eq!(*probed.lock().unwrap(), std::slice::from_ref(&hub));
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    assert_eq!(metrics_exposures(agent), hub);
    let admitted = || {
        let runs = agent.runs();
        let tables = runs
            .iter()
            .filter(|run| run.node == EXPORTER && run.kind == action::FIREWALL_APPLY);
        let sets = tables.map(|run| run.params["snapshot"]["source_sets"][&name].to_string());
        sets.filter(|set| set.contains(&scraper)).count()
    };
    assert_eq!(admitted(), 0);

    // Prometheus is another matter: its way has to open before it starts.
    let creates = async || orders(&app, action::PROCESS_CREATE).await;
    let before = creates().await;
    let refused = deploy().await;
    let failed = outcome(&app, &refused, "metrics.enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = refused["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(creates().await, before);
    db::firewall::delete(deny).await.unwrap();
    settled(&app, &deploy().await, "metrics.enable").await;
    serves(&app, &[("node-exporter", port)]).await;
    let runs = agent.runs();
    let mut starts = runs
        .iter()
        .enumerate()
        .filter(|(_, run)| run.kind == action::PROCESS_CREATE);
    let prometheus = starts.nth(before).unwrap().0;
    let table = runs[..prometheus]
        .iter()
        .rfind(|run| run.node == EXPORTER && run.kind == action::FIREWALL_APPLY);
    let table = &table.unwrap().params["snapshot"]["source_sets"][&name];
    assert!(table.to_string().contains(&scraper), "{table}");
    server.abort();
}

/// An exporter that enrolls while Prometheus starts opened to the Hub alone, and opens to Prometheus before it is done.
#[laravel::test(app = failing_first_create)]
async fn an_exporter_opens_to_a_prometheus_that_started_meanwhile(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let deployed = accepted(&app.post(METRICS).json(json!({"node": NODE})).await);
    let failed = outcome(&app, &deployed, "metrics.enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let owner = db::processes::Owner::Node(NODE.into());
    let made = db::processes::list_processes(&owner, None, 10).await;
    let [prometheus] = &made.unwrap()[..] else {
        panic!("only Prometheus was tried")
    };
    let state = state(&app).await;
    strict_node(&state, EXPORTER).await;

    let probe = Arc::new((Notify::new(), Notify::new()));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let held = Arc::clone(&probe);
    let answer = move || async move {
        held.0.notify_one();
        held.1.notified().await;
        ([(header::CONTENT_TYPE, "text/plain")], METRICS_TEXT)
    };
    let router = Router::new().route("/metrics", get(answer));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let put = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "external", "port": port}))
        .await;
    probe.0.notified().await;
    let agent = state.bus.agent().unwrap();
    let name = format!("node-exporter-{port}-tcp-wireguard");
    let hub = SERVING_IP.to_string();
    let alone = (name.clone(), vec![hub.clone()]);
    assert_eq!(metrics_exposures(agent), [alone]);
    db::processes::set_state(prometheus.id, "active", None, Some("running"), Utc::now())
        .await
        .unwrap();
    probe.1.notify_one();
    settled(&app, &accepted(&put), "metrics.exporter_enable").await;
    // No turn of the derivation in between.
    let both = (name, vec![hub, NODE_IP.to_string()]);
    assert_eq!(metrics_exposures(agent), [both]);
    server.abort();
}

static SHARED: Machine = Machine::new();

fn losing_verification() -> Application {
    failing_node(
        &[
            (action::METRICS_EXPORTER_CONVERGE, 1, CUT),
            (action::METRICS_EXPORTER_CONVERGE, 2, CUT),
            (action::METRICS_EXPORTER_REMOVE, 2, "node.offline"),
        ],
        Some(&SHARED),
    )
}

/// The external exporter is the distribution's own unit. Host mode takes it over and loses the node before it can verify that, so
/// the unit goes back to whom it belongs to: it never stops, and selecting it again finds it.
#[laravel::test(app = losing_verification)]
async fn a_takeover_that_fails_gives_the_external_unit_back(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (port, server) = unit_port(&SHARED).await;
    let (other, second) = unit_port(&SHARED).await;
    SHARED.unit.store(port, Ordering::Relaxed);
    let external = || json!({"mode": "external", "port": port});
    let earlier = [("node-exporter", port)];
    enrolled_exporter(&app, external()).await;
    for wanted in [port, other] {
        let refused = refused_exporter(&app, json!({"port": wanted})).await;
        assert_eq!(
            refused.error_code.as_deref(),
            Some("metrics.exporter_not_running")
        );
        SHARED.cut.store(false, Ordering::Relaxed);
        serves(&app, &earlier).await;
        enrolled_exporter(&app, external()).await;
        assert_eq!(SHARED.unit.load(Ordering::Relaxed), port);
        serves(&app, &earlier).await;
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "external")
            .assert_json_path("data.exporters.0.node_exporter", "running");
    }
    // It is not Orbit's to stop when the selection ends either.
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
    assert_eq!(SHARED.unit.load(Ordering::Relaxed), port);
    serves(&app, &[]).await;
    server.abort();
    second.abort();
}

fn failing_third_create() -> Application {
    // The first two are the stack's.
    exporters_failing(&[(action::PROCESS_CREATE, 3, "docker.pull_failed")])
}

fn losing_a_create() -> Application {
    exporters_failing(&[(action::PROCESS_CREATE, 3, LOST)])
}

/// The Hub never heard that cAdvisor started. Docker knows, so what answers on its port is no external exporter.
#[laravel::test(app = losing_a_create)]
async fn a_cadvisor_whose_start_was_never_heard_of_is_no_external_exporter(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (native, unit) = start_exporter("text/plain").await;
    refused_exporter(&app, json!({"port": native})).await;
    let host = [("node-exporter", native)];
    serves(&app, &host).await;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 19102))
        .await
        .unwrap();
    let answer = || async { ([(header::CONTENT_TYPE, "text/plain")], METRICS_TEXT) };
    let router = Router::new().route("/metrics", get(answer));
    let cadvisor = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let refused = refused_exporter(&app, json!({"mode": "external", "port": 19102})).await;
    assert_eq!(
        refused.error_code.as_deref(),
        Some("metrics.exporter_port_managed")
    );
    for kind in [action::PROCESS_DESTROY, action::METRICS_EXPORTER_REMOVE] {
        assert_eq!(orders(&app, kind).await, 0, "{kind}");
    }
    serves(&app, &host).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.node_exporter", "running");
    cadvisor.abort();
    // A repeat makes it known.
    enrolled_exporter(&app, json!({"port": native})).await;
    serves(&app, &[("cadvisor", 19102), ("node-exporter", native)]).await;
    unit.abort();
}

/// A cAdvisor whose image never came has no port. Another exporter there is one like any other, until cAdvisor runs.
#[laravel::test(app = failing_third_create)]
async fn the_port_of_a_cadvisor_that_was_never_made_is_free(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (native, unit) = start_exporter("text/plain").await;
    refused_exporter(&app, json!({"port": native})).await;
    serves(&app, &[("node-exporter", native)]).await;

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 19102))
        .await
        .unwrap();
    let answer = || async { ([(header::CONTENT_TYPE, "text/plain")], METRICS_TEXT) };
    let router = Router::new().route("/metrics", get(answer));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let external = || json!({"mode": "external", "port": 19102});
    enrolled_exporter(&app, external()).await;
    serves(&app, &[("node-exporter", 19102)]).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running");
    assert_eq!(processes().await, Vec::<String>::new());
    server.abort();

    enrolled_exporter(&app, json!({"port": native})).await;
    let host = [("cadvisor", 19102), ("node-exporter", native)];
    serves(&app, &host).await;
    let refused = refused_exporter(&app, external()).await;
    assert_eq!(
        refused.error_code.as_deref(),
        Some("metrics.exporter_port_managed")
    );
    serves(&app, &host).await;
    unit.abort();
}

/// Lets every held order of the agents answer.
async fn release(app: &Application) {
    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    agent.hold(false);
    for (node, receipt) in agent.drain_pending() {
        assert!(state.bus.deliver_receipt(&node, receipt));
    }
}

fn working_node() -> Application {
    exporters_failing(&[])
}

/// An operator's deny on `EXPORTER` for Prometheus alone.
async fn deny_scraper(port: &str) -> i64 {
    let scraper = NODE_IP.to_string();
    let rule = db::firewall::NewRule {
        node: EXPORTER,
        action: "deny",
        port,
        protocol: "tcp",
        source: &scraper,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    deny
}

/// The image of the first Prometheus takes its time. What enrolls meanwhile has to let it in, or stays out.
#[laravel::test(app = working_node)]
async fn an_exporter_that_enrolls_during_the_first_pull_lets_prometheus_in(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    refresh(&state).await;
    let deny = deny_scraper("1:65535").await;
    let (port, server) = start_exporter("text/plain").await;
    let external = || json!({"mode": "external", "port": port});

    agent.hold_nth_kind(action::PROCESS_CREATE, 1);
    let deployed = accepted(&app.post(METRICS).json(json!({"node": NODE})).await);
    agent.wait_for_held_receipt().await;
    let refused = refused_exporter(&app, external()).await;
    assert_eq!(refused.error_code.as_deref(), Some(paths::NOT_OPEN));
    let targets = async || {
        let groups = app.get(DISCOVERY).with_ip(NODE_IP).await.json();
        let groups = groups.as_array().unwrap().iter();
        groups
            .filter(|group| group["labels"]["node"] == EXPORTER)
            .count()
    };
    assert_eq!(targets().await, 0);
    // One that lets it in does so before Prometheus runs, and for good.
    db::firewall::delete(deny).await.unwrap();
    enrolled_exporter(&app, external()).await;
    refresh(&state).await;
    let both = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let open = [(format!("node-exporter-{port}-tcp-wireguard"), both)];
    assert_eq!(metrics_exposures(agent), open);
    release(&app).await;
    settled(&app, &deployed, "metrics.enable").await;
    serves(&app, &[("node-exporter", port)]).await;
    server.abort();
}

static FRESH: Machine = Machine::new();

fn installing_slowly() -> Application {
    failing_node(&[], Some(&FRESH))
}

/// Disables the exporter, and checks that it stays so: after a Hub restart and when the node converges.
async fn stays_disabled(app: &Application) {
    let converged = orders(app, action::METRICS_EXPORTER_CONVERGE).await;
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(app, &accepted(&disable), "metrics.exporter_disable").await;
    serves(app, &[]).await;
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    let after = orders(app, action::METRICS_EXPORTER_CONVERGE).await;
    assert_eq!(after, converged);
    serves(app, &[]).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", false)
        .assert_json_path("data.exporters.0.node_exporter", "missing");
}

/// Prometheus starts while the package of a node's first exporter installs, and the port does not let it in.
#[laravel::test(app = installing_slowly)]
async fn a_first_enrollment_that_is_refused_late_can_be_disabled(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let (port, server) = unit_port(&FRESH).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    refresh(&state).await;
    deny_scraper(&port.to_string()).await;
    agent.hold_nth_kind(action::METRICS_EXPORTER_CONVERGE, 1);
    let put = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"port": port}))
        .await;
    let put = accepted(&put);
    agent.wait_for_held_receipt().await;
    let deployed = accepted(&app.post(METRICS).json(json!({"node": NODE})).await);
    let runs = "SELECT COUNT(*) FROM processes WHERE name LIKE 'metrics-prometheus-%' AND runtime_status = 'running'";
    while db::sql(runs).unwrap().scalar::<i64>().await.unwrap() != Some(1) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    release(&app).await;
    let failed = outcome(&app, &put, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = put["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
    settled(&app, &deployed, "metrics.enable").await;
    serves(&app, &[]).await;

    stays_disabled(&app).await;
    assert_eq!(FRESH.unit.load(Ordering::Relaxed), 0);
    assert!(!FRESH.taken.load(Ordering::Relaxed));
    server.abort();
}

static ADOPTED: Machine = Machine::new();

fn losing_the_first_verification() -> Application {
    failing_node(
        &[(action::METRICS_EXPORTER_CONVERGE, 1, CUT)],
        Some(&ADOPTED),
    )
}

/// A first host enrollment that never succeeded did not make a unit that ran before Orbit's to stop.
#[laravel::test(app = losing_the_first_verification)]
async fn disabling_a_first_enrollment_that_failed_gives_the_unit_back(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (before, first) = unit_port(&ADOPTED).await;
    let (port, second) = unit_port(&ADOPTED).await;
    ADOPTED.unit.store(before, Ordering::Relaxed);
    let refused = refused_exporter(&app, json!({"port": port})).await;
    assert_eq!(
        refused.error_code.as_deref(),
        Some("metrics.exporter_not_running")
    );
    serves(&app, &[]).await;
    stays_disabled(&app).await;
    assert_eq!(ADOPTED.unit.load(Ordering::Relaxed), before);
    first.abort();
    second.abort();
}

static RETRIED: Machine = Machine::new();

fn refusing_the_removal() -> Application {
    failing_node(
        &[
            (action::METRICS_EXPORTER_REMOVE, 1, "node.offline"),
            (action::METRICS_EXPORTER_REMOVE, 4, "node.offline"),
        ],
        Some(&RETRIED),
    )
}

/// A host enrollment that succeeded made the unit Orbit's to stop, also one that ran before, and also when the node was away the
/// first time.
#[laravel::test(app = refusing_the_removal)]
async fn a_repeated_removal_stops_a_unit_that_was_enrolled(app: Application) {
    let _grafana = strict_fleet(&app).await;
    let (before, first) = unit_port(&RETRIED).await;
    let (port, second) = unit_port(&RETRIED).await;
    let host = [("cadvisor", 19102), ("node-exporter", port)];
    let stopped = async |removals: usize| {
        assert_eq!(
            orders(&app, action::METRICS_EXPORTER_REMOVE).await,
            removals
        );
        assert_eq!(RETRIED.unit.load(Ordering::Relaxed), 0);
        assert!(!RETRIED.taken.load(Ordering::Relaxed));
        let state = state(&app).await;
        let runs = state.bus.agent().unwrap().runs();
        let last = runs
            .iter()
            .rfind(|run| run.kind == action::METRICS_EXPORTER_REMOVE);
        assert_eq!(last.unwrap().params, json!({}));
    };
    RETRIED.unit.store(before, Ordering::Relaxed);
    enrolled_exporter(&app, json!({"port": port})).await;
    serves(&app, &host).await;
    let disable = accepted(&app.request(Method::DELETE, EXPORTERS).await);
    let failed = outcome(&app, &disable, "metrics.exporter_disable").await;
    assert_eq!(failed, OperationStatus::Failed);
    assert_eq!(RETRIED.unit.load(Ordering::Relaxed), port);
    stays_disabled(&app).await;
    stopped(2).await;
    let agent = state(&app).await;
    let caddy = metrics_exposures(agent.bus.agent().unwrap());
    assert_eq!(caddy, []);

    // The same when Docker took over from it, and it neither went nor answers any more.
    RETRIED.unit.store(before, Ordering::Relaxed);
    enrolled_exporter(&app, json!({"port": port})).await;
    serves(&app, &host).await;
    RETRIED.cut.store(true, Ordering::Relaxed);
    let docker = || json!({"mode": "docker"});
    refused_exporter(&app, docker()).await;
    RETRIED.cut.store(false, Ordering::Relaxed);
    let successors = [("cadvisor", 19102), ("node-exporter", 19100)];
    serves(&app, &successors).await;
    assert_eq!(RETRIED.unit.load(Ordering::Relaxed), port);
    enrolled_exporter(&app, docker()).await;
    stopped(5).await;
    serves(&app, &successors).await;
    first.abort();
    second.abort();
}

static CUTOVER: Machine = Machine::new();

fn cutting_over() -> Application {
    failing_node(&[], Some(&CUTOVER))
}

/// Prometheus starts while the image of the Docker node exporter still comes. The new port has to let it in before the native
/// exporter goes.
#[laravel::test(app = cutting_over)]
async fn a_switch_to_docker_lets_a_prometheus_that_started_meanwhile_in_first(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let (native, server) = unit_port(&CUTOVER).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    enrolled_exporter(&app, json!({"port": native})).await;
    refresh(&state).await;
    let deny = deny_scraper("19100").await;

    // The first container is the cAdvisor beside the native exporter.
    agent.hold_nth_kind(action::PROCESS_CREATE, 2);
    let docker = || json!({"mode": "docker"});
    let put = app.request(Method::PUT, EXPORTERS).json(docker()).await;
    let put = accepted(&put);
    agent.wait_for_held_receipt().await;
    // It ends with a turn on every exporter node, so it waits for this one. Prometheus runs before that.
    let deployed = accepted(&app.post(METRICS).json(json!({"node": NODE})).await);
    let runs = "SELECT COUNT(*) FROM processes WHERE name LIKE 'metrics-prometheus-%' AND runtime_status = 'running'";
    while agent.pending_count() < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (prometheus, docker_node): (Vec<_>, Vec<_>) = agent
        .drain_pending()
        .into_iter()
        .partition(|(node, _)| node == NODE);
    let deliver = |receipts: Vec<(String, orbit_proto::Receipt)>| {
        assert_eq!(receipts.len(), 1);
        for (node, receipt) in receipts {
            assert!(state.bus.deliver_receipt(&node, receipt));
        }
    };
    deliver(prometheus);
    while db::sql(runs).unwrap().scalar::<i64>().await.unwrap() != Some(1) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    deliver(docker_node);
    let failed = outcome(&app, &put, "metrics.exporter_enable").await;
    release(&app).await;
    settled(&app, &deployed, "metrics.enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = put["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(orders(&app, action::METRICS_EXPORTER_REMOVE).await, 0);
    assert_eq!(CUTOVER.unit.load(Ordering::Relaxed), native);
    serves(&app, &[("cadvisor", 19102), ("node-exporter", native)]).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.node_exporter", "running");

    db::firewall::delete(deny).await.unwrap();
    enrolled_exporter(&app, docker()).await;
    serves(&app, &[("cadvisor", 19102), ("node-exporter", 19100)]).await;
    let runs = agent.runs();
    let scraper = NODE_IP.to_string();
    // The table names the set of the port's readers, which other ports can share.
    let admitted = runs.iter().position(|run| {
        let table = &run.params["snapshot"];
        let exposures = table["exposures"].as_array().into_iter().flatten();
        let mut docker = exposures.filter(|exposure| exposure["port"] == 19100);
        run.kind == action::FIREWALL_APPLY
            && docker.any(|exposure| {
                let set = exposure["source"]["set"].as_str().unwrap();
                table["source_sets"][set].to_string().contains(&scraper)
            })
    });
    let removed = runs
        .iter()
        .position(|run| run.kind == action::METRICS_EXPORTER_REMOVE);
    assert!(admitted.unwrap() < removed.unwrap());
    server.abort();
}

/// An exporter enrolled for the Hub alone. A stack makes its node a reader of it, so that way is confirmed before Prometheus
/// starts, and a stack that does not start leaves none.
#[laravel::test(app = testing_exporters)]
async fn a_new_scraper_waits_for_the_exporters_that_are_enrolled(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, EXPORTER).await;
    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let put = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "external", "port": port}))
        .await;
    settled(&app, &accepted(&put), "metrics.exporter_enable").await;
    let name = format!("node-exporter-{port}-tcp-wireguard");
    let open = async |consumers: &[Ipv4Addr]| {
        refresh(&state).await;
        let consumers = consumers.iter().map(ToString::to_string).collect();
        assert_eq!(metrics_exposures(agent), [(name.clone(), consumers)]);
    };
    open(&[SERVING_IP]).await;

    let started = || {
        let runs = agent.runs();
        runs.iter()
            .filter(|run| run.node == NODE && run.kind == action::PROCESS_CREATE)
            .count()
    };
    let refused = async || {
        let post = app.post(METRICS).json(json!({"node": NODE})).await;
        let refused = accepted(&post);
        let failed = outcome(&app, &refused, "metrics.enable").await;
        assert_eq!(failed, OperationStatus::Failed);
        let id = refused["id"].as_str().unwrap().parse().unwrap();
        let operation = db::get_operation(id).await.unwrap().unwrap();
        assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
        assert_eq!(started(), 0);
        let stacks = db::sql("SELECT COUNT(*) FROM metrics_stack").unwrap();
        assert_eq!(stacks.scalar::<i64>().await.unwrap(), Some(0));
    };
    let scraper = NODE_IP.to_string();
    let rule = db::firewall::NewRule {
        node: EXPORTER,
        action: "deny",
        port: "1:65535",
        protocol: "tcp",
        source: &scraper,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    refused().await;
    open(&[SERVING_IP]).await;
    db::firewall::delete(deny).await.unwrap();
    agent.firewall(EXPORTER, |f| f.fails = Some("firewall.apply_failed"));
    refused().await;
    agent.firewall(EXPORTER, |f| f.fails = None);
    open(&[SERVING_IP]).await;

    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    open(&[SERVING_IP, NODE_IP]).await;
    let runs = agent.runs();
    let opened = runs.iter().position(|run| {
        run.node == EXPORTER
            && run.kind == action::FIREWALL_APPLY
            && run.params["snapshot"]["source_sets"][&name]
                .as_array()
                .is_some_and(|set| set.len() == 2)
    });
    let started = runs
        .iter()
        .position(|run| run.node == NODE && run.kind == action::PROCESS_CREATE);
    assert!(opened.unwrap() < started.unwrap());
    // With both sides as they are, a repeat asks nothing of the exporter's node, which can be away.
    state.presence.forget(EXPORTER);
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    server.abort();
}

/// Prometheus reads the exporter of its own node without that node's firewall. The Hub comes from elsewhere, so its way is
/// checked.
#[laravel::test(app = testing_exporters)]
async fn metrics_exporter_enrolls_on_the_strict_node_of_its_scraper(app: Application) {
    use orbit_hub_core::firewall::{exposures::refresh, paths};

    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    strict_node(&state, NODE).await;
    refresh(&state).await;
    let put = || {
        let docker = json!({"mode": "docker"});
        app.request(Method::PUT, "/api/v1/metrics/exporters/services")
            .json(docker)
    };
    let hub = SERVING_IP.to_string();
    let rule = db::firewall::NewRule {
        node: NODE,
        action: "deny",
        port: "19100",
        protocol: "tcp",
        source: &hub,
        label: None,
    };
    let deny = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    db::sql("UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1")
        .unwrap()
        .bind(deny)
        .statement()
        .await
        .unwrap();
    let refused = accepted(&put().await);
    let failed = outcome(&app, &refused, "metrics.exporter_enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = refused["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));

    db::firewall::delete(deny).await.unwrap();
    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
    refresh(&state).await;
    let open = metrics_exposures_on(agent, NODE);
    let names: Vec<&str> = open.iter().map(|(name, _)| name.as_str()).collect();
    let both = [
        "cadvisor-19102-tcp-wireguard",
        "node-exporter-19100-tcp-wireguard",
    ];
    assert_eq!(names, both);
    assert!(open.iter().all(|(_, admitted)| *admitted == [hub.clone()]));
}

#[laravel::test(app = testing_exporters)]
async fn metrics_switches_between_docker_and_external_exporters(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let docker = tool(
        &app,
        "metrics-exporter-enable",
        json!({"node": EXPORTER, "mode": "docker"}),
    )
    .await;
    settled(&app, &docker["operation"], "metrics.exporter_enable").await;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let starts: Vec<_> = agent
        .runs()
        .into_iter()
        .filter(|run| run.node == EXPORTER && run.kind == action::PROCESS_CREATE)
        .collect();
    assert_eq!(starts.len(), 2);
    let cadvisor_id = starts[1].params["process_id"].as_i64().unwrap();
    db::processes::set_state(cadvisor_id, "failed", None, None, Utc::now())
        .await
        .unwrap();

    let discover = || app.get(DISCOVERY).with_ip(NODE_IP);
    let docker_groups = discover().await.json();
    let (wrong_port, wrong_server) = start_exporter("application/json").await;
    let before = agent.runs().len();
    let rejected = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "external", "port": wrong_port}))
        .await;
    assert_exporter_probe_failed(&app, &accepted(&rejected)).await;
    wrong_server.abort();
    assert_eq!(agent.runs().len(), before);
    discover().await.assert_exact_json(docker_groups);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "docker")
        .assert_json_path("data.exporters.0.cadvisor", "failed");

    let (port, server) = start_exporter("Application/OpenMetrics-Text; version=1.0.0").await;
    let external = tool(
        &app,
        "metrics-exporter-enable",
        json!({"node": EXPORTER, "mode": "external", "port": port}),
    )
    .await;
    settled(&app, &external["operation"], "metrics.exporter_enable").await;
    let destroys = agent.runs();
    let mut destroyed: Vec<_> = destroys[before..]
        .iter()
        .filter(|run| run.node == EXPORTER && run.kind == action::PROCESS_DESTROY)
        .map(|run| run.params["process_id"].as_i64().unwrap())
        .collect();
    destroyed.sort_unstable();
    assert_eq!(
        destroyed,
        [
            starts[0].params["process_id"].as_i64().unwrap(),
            cadvisor_id,
        ]
    );
    assert!(
        db::processes::list_processes(&db::processes::Owner::Node(EXPORTER.into()), None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    let groups = discover().await.json();
    let node_groups: Vec<_> = groups
        .as_array()
        .unwrap()
        .iter()
        .filter(|group| group["labels"]["node"] == EXPORTER)
        .collect();
    assert_eq!(
        json!(node_groups),
        json!([
            {"targets": [format!("127.0.0.1:{port}")], "labels": {"job": "node_exporter", "node": EXPORTER}}
        ])
    );
    app.get(METRICS_STATUS).await.assert_json_path(
        "data.exporters",
        json!([{
            "node": EXPORTER, "enabled": true, "online": true, "mode": "external",
            "port": port, "node_exporter": "running", "cadvisor": "missing"
        }]),
    );

    let before_hook = agent.runs().len();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(agent.runs().len(), before_hook);
    discover().await.assert_exact_json(groups);

    let docker = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "docker"}))
        .await;
    settled(&app, &accepted(&docker), "metrics.exporter_enable").await;
    app.get(METRICS_STATUS).await.assert_json_path(
        "data.exporters",
        json!([{
            "node": EXPORTER, "enabled": true, "online": true, "mode": "docker",
            "port": 19100, "node_exporter": "running", "cadvisor": "running"
        }]),
    );
    server.abort();
}

#[laravel::test(app = testing)]
async fn metrics_credentials_reset_recovers_a_grafana_change_after_failed_promotion(
    app: Application,
) {
    let grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    app.get(CREDENTIALS).await.assert_status(409);
    app.post(RESET).await.assert_status(409);
    let deployed = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &deployed["operation"], "metrics.enable").await;

    let old = grafana.password();
    assert_ne!(old, "admin");
    app.get(CREDENTIALS)
        .await
        .assert_ok()
        .assert_header("cache-control", "no-store")
        .assert_exact_json(json!({"data": {
            "url": "https://metrics.orbit", "username": "admin", "password": old
        }}));
    app.post(RESET)
        .json(json!({"password": "unaccepted-input"}))
        .await
        .assert_status(422);

    let started = tool(&app, "metrics-credentials-reset", json!({})).await;
    settled(&app, &started["operation"], "metrics.credentials_reset").await;
    let active = grafana.password();
    assert_ne!(active, old);
    assert_eq!(stored_password().await, active);

    // Reproduce losing the SQLite write after Grafana has changed its password.
    db::sql(
        "CREATE TRIGGER refuse_promotion BEFORE UPDATE ON metrics_credentials
             BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let reset = |key| app.post(RESET).header("Idempotency-Key", key);
    let failed = reset("interrupted").await;
    failed.assert_status(202);
    let original = failed.json();
    assert_eq!(
        outcome(&app, &original["data"], "metrics.credentials_reset").await,
        OperationStatus::Failed
    );
    let pending = grafana.password();
    assert_ne!(pending, active);
    assert_eq!(stored_password().await, active);
    let staged = db::sql("SELECT password FROM metrics_pending_password")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    assert_ne!(staged.try_get::<String>(0).unwrap(), pending);
    assert_eq!(
        staged.try_get::<Encrypted<String>>(0).unwrap().as_str(),
        pending
    );
    app.get(CREDENTIALS)
        .await
        .assert_json_path("data.password", &pending);

    db::sql("DROP TRIGGER refuse_promotion")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let retry = reset("recover").await;
    retry.assert_status(202);
    let recovered = retry.json();
    settled(&app, &recovered["data"], "metrics.credentials_reset").await;
    assert_eq!(grafana.password(), pending);
    assert_eq!(stored_password().await, pending);
    assert!(
        db::sql("SELECT 1 FROM metrics_pending_password")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .is_none()
    );

    let replay = reset("recover").await;
    replay.assert_status(202);
    assert_eq!(replay.json()["data"]["id"], recovered["data"]["id"]);
    let replay = reset("interrupted").await;
    replay.assert_status(202);
    assert_eq!(replay.json()["data"]["id"], original["data"]["id"]);
    assert_operations_hold_none_of(&[&old, &active, &pending]).await;
    let activity =
        db::sql("SELECT properties FROM activities WHERE command LIKE 'metrics:credentials%'")
            .unwrap()
            .select()
            .await
            .unwrap();
    assert!(!activity.is_empty());
    for row in activity {
        let properties: String = row.try_get(0).unwrap();
        assert!(
            [&old, &active, &pending, &"unaccepted-input".to_owned()]
                .iter()
                .all(|secret| !properties.contains(secret.as_str()))
        );
    }
}

async fn stored_password() -> String {
    let row = db::sql("SELECT password FROM metrics_credentials")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
    let password = row.try_get::<Encrypted<String>>(0).unwrap().into_inner();
    assert_ne!(row.try_get::<String>(0).unwrap(), password);
    password
}

#[laravel::test(app = testing)]
async fn metrics_grafana_authorization_requires_a_registered_peer_with_hub_access(
    app: Application,
) {
    let now = Utc::now();
    seed_metrics_node(&app).await;
    let operator = Ipv4Addr::new(10, 44, 0, 10);
    db::access::insert_operator_node("operator", &operator.to_string(), "macos", now)
        .await
        .unwrap();
    db::access::add_grant("operator", NODE, now).await.unwrap();
    db::sql("INSERT INTO metrics_stack (id, node, domain, deployment) VALUES (1, (SELECT id FROM nodes WHERE name = ?1), 'metrics.orbit', 'fixture')")
        .unwrap().bind(NODE).statement().await.unwrap();

    let forward = |peer: Ipv4Addr| {
        app.get(AUTHORIZE)
            .with_ip(NODE_IP)
            .header(PEER_HEADER, peer.to_string())
    };
    app.get(AUTHORIZE).await.assert_status(204);
    app.get(AUTHORIZE).with_ip(NODE_IP).await.assert_forbidden();
    app.get(AUTHORIZE)
        .with_ip(operator)
        .await
        .assert_forbidden();
    app.get(CREDENTIALS)
        .with_ip(operator)
        .await
        .assert_forbidden();
    app.post(RESET).with_ip(operator).await.assert_forbidden();
    for unknown in [
        Ipv4Addr::new(10, 44, 0, 32),
        Ipv4Addr::LOCALHOST,
        Ipv4Addr::new(192, 0, 2, 1),
    ] {
        app.get(AUTHORIZE)
            .with_ip(unknown)
            .header("X-Forwarded-For", SERVING_IP.to_string())
            .await
            .assert_forbidden();
        forward(unknown).await.assert_forbidden();
    }
    app.get(AUTHORIZE)
        .with_ip(operator)
        .header(PEER_HEADER, SERVING_IP.to_string())
        .await
        .assert_forbidden();
    db::access::add_grant("operator", SERVING_NODE, now)
        .await
        .unwrap();
    app.get(AUTHORIZE)
        .with_ip(operator)
        .await
        .assert_status(204);
    forward(operator).await.assert_forbidden();
    forward(SERVING_IP).await.assert_status(204);

    db::sql("UPDATE metrics_stack SET readiness = 'ready' WHERE id = 1")
        .unwrap()
        .statement()
        .await
        .unwrap();
    forward(operator).await.assert_status(204);
    forward(operator)
        .header("Host", format!("{SERVING_IP}:8080"))
        .await
        .assert_status(204);
    forward(operator)
        .header("Host", "metrics.orbit")
        .await
        .assert_status(403)
        .assert_json_path("error.code", "peer.origin_forbidden");

    let reply = app
        .post("/mcp")
        .with_ip(operator)
        .json(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": "metrics-grafana-authorize", "arguments": {}}
        }))
        .await;
    reply
        .assert_ok()
        .assert_json_path("result.isError", false)
        .assert_json_path("result.content.0.text", "Done (HTTP 204).");

    db::access::remove_grant("operator", SERVING_NODE)
        .await
        .unwrap();
    app.get(AUTHORIZE)
        .with_ip(operator)
        .await
        .assert_forbidden();
    forward(operator).await.assert_forbidden();
    assert!(
        db::sql("SELECT 1 FROM activities WHERE command = 'metrics:grafana:authorize'")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .is_none()
    );
}

fn testing_native_exporters() -> Application {
    native_exporter_app(false)
}

fn testing_native_exporters_with_docker() -> Application {
    native_exporter_app(true)
}

fn native_exporter_app(docker_available: bool) -> Application {
    crate::app::testing_mcp_with(move |state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let attempts = AtomicUsize::new(0);
        let refresh_failed = AtomicBool::new(false);
        let listener = Mutex::new(Value::Null);
        let agent = Agent::new(move |kind, params| match kind {
            action::PROCESS_CREATE => Ok(json!({"state": "running"})),
            rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
            rpc::kind::DOCKER_AVAILABLE => Ok(json!(docker_available)),
            action::METRICS_EXPORTER_CONVERGE
                if docker_available && attempts.fetch_add(1, Ordering::Relaxed) == 0 =>
            {
                Err(orbit_proto::ActionError::coded(
                    "action.unknown",
                    "agent is still on the previous release",
                ))
            }
            action::METRICS_CADDY_CONFIGURE
                if !params["caddy_metrics"].is_null()
                    && !refresh_failed.swap(true, Ordering::Relaxed) =>
            {
                Err(orbit_proto::ActionError::coded(
                    "metrics.listener_unavailable",
                    "node became unavailable during refresh",
                ))
            }
            action::METRICS_EXPORTER_CONVERGE | action::METRICS_CADDY_CONFIGURE => {
                let configured = params["caddy_metrics"].clone();
                *listener.lock().unwrap() = configured.clone();
                Ok(json!({
                    "docker_available": docker_available,
                    "caddy_metrics_configured": !configured.is_null()
                }))
            }
            action::METRICS_EXPORTER_REMOVE => {
                *listener.lock().unwrap() = Value::Null;
                Ok(json!({}))
            }
            rpc::kind::CADDY_METRICS_DISCOVERY => {
                let listener = listener.lock().unwrap().clone();
                Ok(if listener.is_null() {
                    Value::Null
                } else {
                    json!({"listener": listener, "instances": [57, 58]})
                })
            }
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = testing_native_exporters_with_docker)]
async fn metrics_switches_from_legacy_docker_to_native_exporters_and_direct_web_targets(
    app: Application,
) {
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let (port, _exporter) = start_exporter("text/plain").await;
    db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
        VALUES (42, 'Site', 'site', 'site', 'laravel', 'public', ?1, ?1)",
    )
    .unwrap()
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    db::sql("INSERT INTO instances (id, project_id, node, name, status, address, power, created_at, updated_at)
        VALUES (57, 42, (SELECT id FROM nodes WHERE name = ?1), 'routed', 'active', '10.253.0.8', 'awake', ?2, ?2),
               (58, 42, (SELECT id FROM nodes WHERE name = ?1), 'sleeping', 'active', '10.253.0.9', 'asleep', ?2, ?2),
               (59, 42, (SELECT id FROM nodes WHERE name = ?1), 'unrouted', 'active', '10.253.0.10', 'awake', ?2, ?2)")
        .unwrap().bind(EXPORTER).bind(db::ts(Utc::now())).statement().await.unwrap();

    let deploy = || app.post(METRICS).json(json!({"node": NODE}));
    let stack = deploy().await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    let docker = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "docker"}))
        .await;
    settled(&app, &accepted(&docker), "metrics.exporter_enable").await;
    let discover = || app.get(DISCOVERY).with_ip(NODE_IP);
    let legacy = discover().await.json();
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();

    // A Node that converges keeps its Docker exporter. Orbit asks whether it runs, and changes nothing.
    let before_hook = agent.runs().len();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    let asked: Vec<_> = agent.runs().drain(before_hook..).map(|r| r.kind).collect();
    assert_eq!(asked, [rpc::kind::DOCKER_PROCESS_STATE]);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", true)
        .assert_json_path("data.exporters.0.mode", "docker");
    discover().await.assert_exact_json(legacy.clone());

    let put_host = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"port": port}))
    };
    let old_agent = put_host().await;
    old_agent.assert_status(202);
    let old_operation = old_agent.json();
    assert_eq!(
        outcome(&app, &old_operation["data"], "metrics.exporter_enable").await,
        OperationStatus::Failed
    );
    let id = old_operation["data"]["id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(
        db::get_operation(id)
            .await
            .unwrap()
            .unwrap()
            .error_code
            .as_deref(),
        Some("metrics.agent_upgrade_required")
    );
    discover().await.assert_exact_json(legacy);

    let host = put_host().await;
    settled(&app, &accepted(&host), "metrics.exporter_enable").await;

    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.port", port)
        .assert_json_path("data.exporters.0.cadvisor", "running");
    let exporter_groups = |groups: &Value| {
        groups
            .as_array()
            .unwrap()
            .iter()
            .filter(|group| group["labels"]["node"] == EXPORTER)
            .cloned()
            .collect::<Vec<_>>()
    };
    let mut expected = vec![
        json!({"targets": [format!("127.0.0.1:{port}")], "labels": {"job": "node_exporter", "node": EXPORTER}}),
        json!({"targets": ["127.0.0.1:19102"], "labels": {"job": "cadvisor", "node": EXPORTER, "__orbit_reads_instances": "true"}}),
        json!({"targets": ["127.0.0.1:19101"], "labels": {"job": "caddy", "node": EXPORTER, "__metrics_path__": "/metrics"}}),
    ];
    assert_eq!(exporter_groups(&discover().await.json()), expected);

    // Also opt in the sleeping and unrouted Instances to preserve the existing eligibility checks.
    for id in [57, 58, 59] {
        db::instances::set_metrics(id, Some(true), Utc::now())
            .await
            .unwrap();
    }
    expected.push(json!({"targets": ["127.0.0.1:19101"], "labels": {"job": "frankenphp", "node": EXPORTER, "__metrics_path__": "/frankenphp/57", "orbit_instance": "57"}}));
    let groups = discover().await.json();
    assert_eq!(exporter_groups(&groups), expected);
    let runs = agent.runs();
    let destroys: Vec<_> = runs
        .iter()
        .filter(|run| run.node == EXPORTER && run.kind == action::PROCESS_DESTROY)
        .collect();
    let legacy_node = runs
        .iter()
        .find(|run| {
            run.params["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("metrics-node-exporter-"))
        })
        .unwrap();
    assert_eq!(destroys.len(), 1);
    assert_eq!(
        destroys[0].params["process_id"],
        legacy_node.params["process_id"]
    );
    assert_eq!(
        runs.iter()
            .filter(|run| run.node == EXPORTER && run.kind == action::PROCESS_CREATE)
            .count(),
        2
    );

    let stack = app.request(Method::DELETE, METRICS).await;
    settled(&app, &accepted(&stack), "metrics.disable").await;
    let clear = agent
        .runs()
        .into_iter()
        .find(|run| run.kind == action::METRICS_CADDY_CONFIGURE)
        .unwrap();
    assert_eq!(clear.params, json!({"caddy_metrics": null}));
    // The only removal so far undid the first try, which the agent of the previous release refused.
    let runs = agent.runs();
    let removals = runs
        .iter()
        .filter(|run| run.kind == action::METRICS_EXPORTER_REMOVE);
    assert_eq!(
        removals.map(|run| &run.params).collect::<Vec<_>>(),
        [&json!({"give_back": true})]
    );

    let stack = deploy().await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    let mut without_web_targets = groups.as_array().unwrap().clone();
    without_web_targets.retain(|group| {
        group["labels"]["orbit_instance"].is_null() && group["labels"]["job"] != "caddy"
    });
    discover()
        .await
        .assert_exact_json(json!(without_web_targets));
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    discover().await.assert_exact_json(&groups);
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
    // A host selection's unit is Orbit's to stop.
    let runs = agent.runs();
    let mut removals = runs
        .iter()
        .filter(|run| run.kind == action::METRICS_EXPORTER_REMOVE);
    assert_eq!(removals.next_back().unwrap().params, json!({}));
    assert_eq!(removals.count(), 1);
    let before_hook = agent.runs().len();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(agent.runs().len(), before_hook);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node", EXPORTER)
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.enabled", false)
        .assert_json_path("data.exporters.0.node_exporter", "missing")
        .assert_json_path("data.exporters.0.cadvisor", "missing");
    assert!(
        db::sql("SELECT 1 FROM metrics_exporters WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND enabled = 0 AND docker_available = 0 AND caddy_metrics_port IS NULL")
            .unwrap()
            .bind(EXPORTER)
            .select_one()
            .await
            .unwrap()
            .is_some()
    );
    let mut without_exporter = groups.as_array().unwrap().clone();
    without_exporter.retain(|group| group["labels"]["node"] != EXPORTER);
    discover().await.assert_exact_json(json!(without_exporter));

    let reenable = put_host().await;
    settled(&app, &accepted(&reenable), "metrics.exporter_enable").await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", true);
    discover().await.assert_exact_json(groups);
}

#[laravel::test(app = testing_native_exporters)]
async fn metrics_stack_changes_skip_offline_host_exporters(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let enable = || app.post(METRICS).json(json!({"node": NODE}));
    let disable = || app.request(Method::DELETE, METRICS);
    let (port, _exporter) = start_exporter("text/plain").await;
    let put = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"port": port}))
    };
    settled(&app, &accepted(&enable().await), "metrics.enable").await;
    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;

    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    crate::presence::test_seen(
        EXPORTER,
        "0.1.0",
        Utc::now() - chrono::TimeDelta::minutes(1),
    )
    .await
    .unwrap();
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", true)
        .assert_json_path("data.exporters.0.online", false);

    settled(&app, &accepted(&disable().await), "metrics.disable").await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.enabled", false);
    settled(&app, &accepted(&enable().await), "metrics.enable").await;
    app.get(CREDENTIALS).await.assert_ok();

    settled(&app, &accepted(&disable().await), "metrics.disable").await;
    assert!(
        !agent
            .runs()
            .iter()
            .any(|run| run.node == EXPORTER && run.kind == action::METRICS_CADDY_CONFIGURE)
    );

    crate::presence::test_seen(EXPORTER, "0.1.0", Utc::now())
        .await
        .unwrap();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert!(agent.runs().iter().any(|run| {
        run.node == EXPORTER
            && run.kind == action::METRICS_EXPORTER_CONVERGE
            && run.params["caddy_metrics"].is_null()
    }));
    assert!(
        db::sql("SELECT 1 FROM metrics_exporters WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND enabled = 1 AND caddy_metrics_port IS NULL")
            .unwrap()
            .bind(EXPORTER)
            .select_one()
            .await
            .unwrap()
            .is_some()
    );
}

#[laravel::test(app = testing_native_exporters)]
async fn metrics_probes_native_exporter_and_removes_stale_docker_processes(app: Application) {
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let processes = db::processes::Owner::Node(EXPORTER.into());
    let docker = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "docker"}))
        .await;
    settled(&app, &accepted(&docker), "metrics.exporter_enable").await;
    assert_eq!(
        db::processes::list_processes(&processes, None, 10)
            .await
            .unwrap()
            .len(),
        2
    );

    let (port, server) = start_exporter("text/plain").await;
    let enabled = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"port": port}))
        .await;
    settled(&app, &accepted(&enabled), "metrics.exporter_enable").await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.node_exporter", "running")
        // A native cAdvisor took over from the one in Docker. Nothing listens on its port here.
        .assert_json_path("data.exporters.0.cadvisor", "stopped");
    assert!(
        db::processes::list_processes(&processes, None, 10)
            .await
            .unwrap()
            .is_empty()
    );

    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "missing");
}

#[laravel::test(app = testing_native_exporters)]
async fn metrics_enrolls_macos_on_first_check_in_and_manages_it_through_the_api(app: Application) {
    const MAC: &str = "mini";
    const MAC_EXPORTERS: &str = "/api/v1/metrics/exporters/mini";
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(&app, &accepted(&stack), "metrics.enable").await;

    let ip = Ipv4Addr::LOCALHOST;
    let port = orbit_proto::metrics::NODE_EXPORTER_PORT;
    let listener = TcpListener::bind((ip, port)).await.unwrap();
    let probed = Arc::new(Notify::new());
    let probes = Arc::new(AtomicUsize::new(0));
    let router = Router::new().route(
        "/metrics",
        get({
            let probed = probed.clone();
            let probes = probes.clone();
            move || async move {
                if probes.fetch_add(1, Ordering::Relaxed) == 0 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::CONTENT_TYPE, "text/plain")],
                        "",
                    );
                }
                probed.notify_one();
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/plain")],
                    METRICS_TEXT,
                )
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let now = Utc::now();
    let peer = Ipv4Addr::new(10, 44, 0, 41);
    db::access::insert_operator_node(MAC, &peer.to_string(), "macos", now)
        .await
        .unwrap();
    app.post("/api/v1/nodes/whoami/enroll")
        .with_ip(peer)
        .await
        .assert_ok();
    // Authentication requires a WireGuard peer address. The scrape server is local to the test.
    db::access::set_address(MAC, Some(&ip.to_string()))
        .await
        .unwrap();
    assert!(db::get_node(MAC).await.unwrap().unwrap().seal_key.is_none());
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let exporter_converges = || {
        agent
            .runs()
            .iter()
            .filter(|run| run.kind == action::METRICS_EXPORTER_CONVERGE)
            .count()
    };
    // The Mac reports the Hub's key as pinned. Otherwise each check-in also starts a background `node.converge`, whose
    // hook takes the exporter lock at any later moment and refuses the requests below with `extension.busy`.
    let hub_key = db::hub_key::public_key().await.unwrap();
    let node_state = |node: &str| -> orbit_proto::state::NodeState {
        serde_json::from_value(json!({
            "node": node,
            "observed_at": now,
            "roles": {},
            "tools": {},
            "settings": "s",
            "agent": {
                "version": "0.1.0",
                "started_at": now,
                "seal_key": agent.seal_key(node),
                "hub_public_key": hub_key,
            },
        }))
        .unwrap()
    };
    assert!(crate::presence::test_node_state_put(&state, node_state(MAC), now, true).await);
    tokio::time::timeout(Duration::from_secs(5), probed.notified())
        .await
        .expect("the first macOS heartbeat should trigger a successful exporter probe");
    // The probe runs while auto-enrollment holds this lock, through the selection write.
    let host = app.resolve::<dyn Host>().await;
    drop(host.lock("metrics", "exporter:mini").await.unwrap());
    assert_eq!(probes.load(Ordering::Relaxed), 2);

    let discover = || app.get(DISCOVERY).with_ip(NODE_IP);
    let groups = discover().await.json();
    let mac_targets: Vec<_> = groups
        .as_array()
        .unwrap()
        .iter()
        .filter(|group| group["labels"]["node"] == MAC)
        .collect();
    assert_eq!(
        json!(mac_targets),
        json!([{"targets": ["127.0.0.1:9100"], "labels": {"job": "node_exporter", "node": MAC}}]),
    );
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.node_exporter", "running")
        .assert_json_path("data.exporters.0.cadvisor", "missing");

    let disabled = app.request(Method::DELETE, MAC_EXPORTERS).await;
    settled(&app, &accepted(&disabled), "metrics.exporter_disable").await;
    let runs = agent.runs();
    let mac_runs: Vec<_> = runs.iter().filter(|run| run.node == MAC).collect();
    assert_eq!(mac_runs.len(), 2);
    assert_eq!(mac_runs[0].kind, action::METRICS_EXPORTER_CONVERGE);
    assert_eq!(
        mac_runs[0].params,
        json!({"wireguard_ip": ip, "port": port, "caddy_metrics": null})
    );
    assert_eq!(mac_runs[1].kind, action::METRICS_EXPORTER_REMOVE);
    let without_mac: Vec<_> = groups
        .as_array()
        .unwrap()
        .iter()
        .filter(|group| group["labels"]["node"] != MAC)
        .collect();
    discover().await.assert_exact_json(json!(without_mac));

    orbit_hub_core::extensions::node_converged(MAC).await;
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.enabled", false);
    assert_eq!(exporter_converges(), 1);

    app.request(Method::PUT, MAC_EXPORTERS)
        .json(json!({"mode": "docker"}))
        .await
        .assert_status(StatusCode::CONFLICT);
    for mode in [json!({}), json!({"mode": "host"})] {
        let enabled = app.request(Method::PUT, MAC_EXPORTERS).json(mode).await;
        settled(&app, &accepted(&enabled), "metrics.exporter_enable").await;
    }
    discover().await.assert_exact_json(&groups);
    let converges_before_wake = exporter_converges();
    state.presence.forget(MAC);
    assert!(crate::presence::test_node_state_put(&state, node_state(MAC), now, true).await);
    assert_eq!(exporter_converges(), converges_before_wake);

    let disabled = app.request(Method::DELETE, MAC_EXPORTERS).await;
    settled(&app, &accepted(&disabled), "metrics.exporter_disable").await;
    let external = app
        .request(Method::PUT, MAC_EXPORTERS)
        .json(json!({"mode": "external"}))
        .await;
    settled(&app, &accepted(&external), "metrics.exporter_enable").await;
    let converges_before_skip = exporter_converges();
    for (node, ip, platform) in [
        ("offline-mac", "10.44.0.42", "macos"),
        ("ipad", "10.44.0.43", "ipados"),
        ("linux-node", "10.44.0.44", "linux"),
    ] {
        db::access::insert_operator_node(node, ip, platform, now)
            .await
            .unwrap();
        let (key, _) = orbit_hub_core::nats_auth::issue_node_key();
        db::enable_node_agent(node, &key).await.unwrap();
        if platform != "macos" {
            assert!(
                crate::presence::test_node_state_put(&state, node_state(node), now, true).await
            );
        }
    }
    for node in [MAC, "offline-mac", "ipad"] {
        orbit_hub_core::extensions::node_converged(node).await;
    }
    assert_eq!(exporter_converges(), converges_before_skip);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "external");
    discover().await.assert_exact_json(&groups);
    server.abort();
}

fn testing_cadvisor_reconcile() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let updates = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| match kind {
            action::PROCESS_CREATE => Ok(json!({"state": "running"})),
            action::PROCESS_UPDATE => {
                if updates.fetch_add(1, Ordering::Relaxed) == 0 {
                    return Err(orbit_proto::ActionError::coded(
                        "process.upgrade_rolled_back",
                        "Docker's health check is unhealthy",
                    ));
                }
                Ok(json!({"outcome": "applied", "state": "running"}))
            }
            rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
            rpc::kind::DOCKER_AVAILABLE => Ok(json!(true)),
            action::METRICS_EXPORTER_CONVERGE => Ok(json!({
                "docker_available": true,
                "caddy_metrics_configured": !params["caddy_metrics"].is_null(),
            })),
            action::METRICS_CADDY_CONFIGURE => Ok(json!({"caddy_metrics_configured": false})),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

#[laravel::test(app = testing_cadvisor_reconcile)]
async fn cadvisor_healthcheck_reconciles_running_legacy_process_targeted_and_idempotently(
    app: Application,
) {
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let (port, server) = start_exporter("text/plain").await;

    // Seed an unrelated Docker process on the same node to prove reconciliation is scoped.
    let unrelated = app
        .post("/api/v1/processes")
        .json(json!({
            "target_type": "node",
            "target_id": EXPORTER,
            "name": "unrelated-cache",
            "runtime": "docker",
            "image": format!("redis@sha256:{}", "b".repeat(64)),
        }))
        .await;
    settled(&app, &accepted(&unrelated), "process.create").await;

    let put = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"port": port}))
    };
    let initial = put().await;
    settled(&app, &accepted(&initial), "metrics.exporter_enable").await;

    // Rewrite the stored cAdvisor process spec to the pre-fix shape (no --docker_only=true or healthcheck_command).
    let owner = db::processes::Owner::Node(EXPORTER.into());
    let cadvisor = db::processes::list_processes(&owner, None, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.name.starts_with("metrics-cadvisor-"))
        .expect("managed cadvisor process");
    let expected_command = json!([
        "--listen_ip=127.0.0.1",
        "--port=19102",
        "--enable_metrics=cpu,memory",
        "--store_container_labels=false",
        "--docker_only=true",
        // The node has the app-dev role.
        "--raw_cgroup_prefix_whitelist=/lxc.payload.",
    ]);
    assert_eq!(cadvisor.spec["startup"]["command"], expected_command);
    let mut all_cgroups_spec = cadvisor.spec.clone();
    all_cgroups_spec["startup"]["command"]
        .as_array_mut()
        .unwrap()
        .retain(|arg| arg != "--docker_only=true");
    let mut legacy_spec = all_cgroups_spec.clone();
    legacy_spec["startup"]
        .as_object_mut()
        .unwrap()
        .remove("healthcheck_command");
    db::processes::set_spec(cadvisor.id, &legacy_spec, Utc::now())
        .await
        .unwrap();

    // Public process:update remains blocked for extension-managed host-inspection processes.
    app.request(Method::PATCH, format!("/api/v1/processes/{}", cadvisor.id))
        .json(json!({"image": cadvisor.spec["image"]}))
        .await
        .assert_status(409)
        .assert_json_path("error.code", "process.extension_managed");

    let expected_healthcheck = json!([
        "wget",
        "-q",
        "-O",
        "/dev/null",
        "http://127.0.0.1:19102/healthz"
    ]);
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();

    // Automatic post-converge hook preserves an already active running legacy cAdvisor as-is.
    let before_auto = agent.runs().len();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    let auto_runs = &agent.runs()[before_auto..];
    assert!(
        auto_runs
            .iter()
            .any(|run| run.node == EXPORTER && run.kind == action::METRICS_EXPORTER_CONVERGE),
        "auto_enroll should still converge the native host exporter: {auto_runs:?}"
    );
    assert!(
        !auto_runs.iter().any(|run| matches!(
            run.kind.as_str(),
            action::PROCESS_UPDATE | action::PROCESS_CREATE | action::PROCESS_DESTROY
        )),
        "auto_enroll must not update, recreate, or destroy a running cAdvisor: {auto_runs:?}"
    );
    let after_auto = db::processes::get_process(cadvisor.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_auto.status, "active");
    assert_eq!(after_auto.spec, legacy_spec);
    assert!(
        after_auto.spec["startup"]
            .get("healthcheck_command")
            .is_none()
    );

    let before = agent.runs().len();

    // Negative: first explicit enable update rolls back -> operation fails, stored spec keeps legacy shape.
    let rolled_back = put().await;
    assert_eq!(
        outcome(&app, &accepted(&rolled_back), "metrics.exporter_enable").await,
        OperationStatus::Failed
    );
    let after_rollback = db::processes::get_process(cadvisor.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after_rollback.status, "active");
    assert_eq!(after_rollback.spec, legacy_spec);
    assert!(
        after_rollback.spec["startup"]
            .get("healthcheck_command")
            .is_none()
    );

    // Positive: explicit host enable applies in-place to the same Process ID with private /healthz.
    let applied = put().await;
    settled(&app, &accepted(&applied), "metrics.exporter_enable").await;
    let updated = db::processes::get_process(cadvisor.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.spec, cadvisor.spec);

    let runs = agent.runs();
    let recent = &runs[before..];
    let process_updates: Vec<_> = recent
        .iter()
        .filter(|run| run.kind == action::PROCESS_UPDATE)
        .collect();
    assert_eq!(process_updates.len(), 2);
    for run in &process_updates {
        assert_eq!(run.node, EXPORTER);
        assert_eq!(run.params["process_id"], json!(cadvisor.id));
        assert_eq!(run.params["startup"]["command"], expected_command);
        assert_eq!(
            run.params["startup"]["healthcheck_command"],
            expected_healthcheck
        );
    }
    assert!(!recent.iter().any(|run| matches!(
        run.kind.as_str(),
        action::PROCESS_CREATE | action::PROCESS_DESTROY
    )));

    // Idempotence: a subsequent explicit host enable does not recreate or update cAdvisor again.
    let after_apply = agent.runs().len();
    let repeat = put().await;
    settled(&app, &accepted(&repeat), "metrics.exporter_enable").await;
    let repeat_runs = &agent.runs()[after_apply..];
    assert!(
        !repeat_runs.iter().any(|run| matches!(
            run.kind.as_str(),
            action::PROCESS_UPDATE | action::PROCESS_CREATE | action::PROCESS_DESTROY
        )),
        "converged cadvisor must not be recreated or updated again: {repeat_runs:?}"
    );

    // Explicit docker-mode enable also reconciles a running cAdvisor in-place, here one that lacks only
    // --docker_only=true, and is idempotent.
    let put_docker = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"mode": "docker"}))
    };
    let switched = put_docker().await;
    settled(&app, &accepted(&switched), "metrics.exporter_enable").await;
    db::processes::set_spec(cadvisor.id, &all_cgroups_spec, Utc::now())
        .await
        .unwrap();

    let before_docker_reconcile = agent.runs().len();
    let docker_reconciled = put_docker().await;
    settled(
        &app,
        &accepted(&docker_reconciled),
        "metrics.exporter_enable",
    )
    .await;
    let docker_runs = &agent.runs()[before_docker_reconcile..];
    let docker_updates: Vec<_> = docker_runs
        .iter()
        .filter(|run| run.kind == action::PROCESS_UPDATE)
        .collect();
    assert_eq!(docker_updates.len(), 1);
    assert_eq!(docker_updates[0].node, EXPORTER);
    assert_eq!(docker_updates[0].params["process_id"], json!(cadvisor.id));
    assert_eq!(
        docker_updates[0].params["startup"]["command"],
        expected_command
    );
    assert_eq!(
        docker_updates[0].params["startup"]["healthcheck_command"],
        expected_healthcheck
    );
    assert!(!docker_runs.iter().any(|run| matches!(
        run.kind.as_str(),
        action::PROCESS_CREATE | action::PROCESS_DESTROY
    )));
    assert_eq!(
        db::processes::get_process(cadvisor.id)
            .await
            .unwrap()
            .unwrap()
            .spec,
        cadvisor.spec
    );

    let after_docker_reconcile = agent.runs().len();
    let docker_repeat = put_docker().await;
    settled(&app, &accepted(&docker_repeat), "metrics.exporter_enable").await;
    let docker_repeat_runs = &agent.runs()[after_docker_reconcile..];
    assert!(
        !docker_repeat_runs.iter().any(|run| matches!(
            run.kind.as_str(),
            action::PROCESS_UPDATE | action::PROCESS_CREATE | action::PROCESS_DESTROY
        )),
        "converged docker-mode cadvisor must not be recreated or updated again: {docker_repeat_runs:?}"
    );

    // Automatic repair via node_converged recreates a failed cAdvisor with the private /healthz probe.
    let back_to_host = put().await;
    settled(&app, &accepted(&back_to_host), "metrics.exporter_enable").await;
    db::processes::set_state(cadvisor.id, "failed", None, None, Utc::now())
        .await
        .unwrap();
    let before_repair = agent.runs().len();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    let repair_runs = &agent.runs()[before_repair..];
    assert!(
        repair_runs
            .iter()
            .any(|run| run.kind == action::PROCESS_DESTROY
                && run.params["process_id"] == json!(cadvisor.id))
    );
    assert!(
        repair_runs
            .iter()
            .any(|run| run.kind == action::PROCESS_CREATE
                && run.params["startup"]["healthcheck_command"] == expected_healthcheck)
    );
    let repaired = db::processes::list_processes(&owner, None, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.name.starts_with("metrics-cadvisor-"))
        .expect("repaired cadvisor process");
    assert_ne!(repaired.id, cadvisor.id);
    assert_eq!(repaired.status, "active");
    assert_eq!(
        repaired.spec["startup"]["healthcheck_command"],
        expected_healthcheck
    );
    server.abort();
}

/// A first deployment that fails leaves the placement and nothing that keeps its node. Once that node is gone, one that
/// takes its name is no scraper and vouches for nobody, and Metrics is deployed again only after it was removed.
#[laravel::test(app = testing_interrupted)]
async fn a_placement_whose_node_is_gone_gives_its_name_no_privilege(app: Application) {
    const REPLACEMENT_IP: Ipv4Addr = Ipv4Addr::new(10, 44, 0, 19);
    seed_metrics_node(&app).await;
    let deploy = async || app.post(METRICS).json(json!({"node": NODE})).await;
    let started = accepted(&deploy().await);
    assert_eq!(
        outcome(&app, &started, "metrics.enable").await,
        OperationStatus::Failed
    );
    let node = db::node_ids::require(NODE).await.unwrap().to_string();
    let placed = async || {
        db::sql("SELECT node FROM metrics_stack")
            .unwrap()
            .scalar::<String>()
            .await
            .unwrap()
    };
    assert_eq!(placed().await.as_deref(), Some(node.as_str()));
    // While the node is there it is the scraper, also under another name.
    for name in ["renamed", NODE] {
        db::sql("UPDATE nodes SET name = ?2 WHERE id = ?1")
            .unwrap()
            .bind(&node)
            .bind(name)
            .update()
            .await
            .unwrap();
        for path in [DISCOVERY, TASK_INSIGHTS] {
            app.get(path).with_ip(NODE_IP).await.assert_ok();
        }
        app.get(AUTHORIZE)
            .with_ip(NODE_IP)
            .header(PEER_HEADER, SERVING_IP.to_string())
            .await
            .assert_status(204);
    }

    let removed = app
        .request(Method::DELETE, format!("/api/v1/nodes/{NODE}"))
        .json(json!({"offline": true, "force": true}))
        .await;
    settled(&app, &accepted(&removed), "node.remove").await;
    assert_eq!(placed().await.as_deref(), Some(node.as_str()));
    // Nobody scrapes from the node that is gone, so a strict node opens an exporter to the Hub alone.
    seed_node(&app, EXPORTER, Ipv4Addr::LOCALHOST).await;
    let hub = state(&app).await;
    let agent = hub.bus.agent().unwrap();
    strict_node(&hub, EXPORTER).await;
    let (port, server) = start_exporter("text/plain; version=0.0.4; charset=utf-8").await;
    let put = app
        .request(Method::PUT, EXPORTERS)
        .json(json!({"mode": "external", "port": port}))
        .await;
    settled(&app, &accepted(&put), "metrics.exporter_enable").await;
    let name = format!("node-exporter-{port}-tcp-wireguard");
    assert_eq!(
        metrics_exposures(agent),
        [(name, vec![SERVING_IP.to_string()])]
    );
    server.abort();
    seed_node(&app, NODE, REPLACEMENT_IP).await;
    let scope = dashboard::Scope::Node {
        id: identity(NODE).await,
    };
    let host = app.resolve::<dyn Host>().await;
    let hub_caller = node_caller(SERVING_NODE).await;
    let asked = query(&*host, &hub_caller, ask(Some(scope), "24h")).await;
    assert_eq!(asked.unwrap_err().code, "metrics.node_unavailable");
    let kinds = agent.runs().into_iter().map(|run| run.kind);
    assert_eq!(
        kinds.filter(|k| k == rpc::kind::METRICS_DASHBOARD).count(),
        0
    );
    for path in [DISCOVERY, TASK_INSIGHTS] {
        app.get(path)
            .with_ip(REPLACEMENT_IP)
            .await
            .assert_status(403)
            .assert_json_path("error.code", "metrics.scraper_required");
    }
    app.get(AUTHORIZE)
        .with_ip(REPLACEMENT_IP)
        .header(PEER_HEADER, SERVING_IP.to_string())
        .await
        .assert_forbidden();
    deploy()
        .await
        .assert_status(409)
        .assert_json_path("error.code", "metrics.node_changed");

    let disable = app.request(Method::DELETE, METRICS).await;
    settled(&app, &accepted(&disable), "metrics.disable").await;
    accepted(&deploy().await);
    app.get(DISCOVERY).with_ip(REPLACEMENT_IP).await.assert_ok();
}

fn testing_interrupted() -> Application {
    crate::app::testing_mcp_with(|state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let agent = Agent::new(|kind, _| match kind {
            action::PROCESS_CREATE => Err(orbit_proto::ActionError::coded(
                "process.failed",
                "the container did not start",
            )),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// What a test on [`instance_host`] says about it.
struct InstanceHost {
    /// Whether Docker answers.
    docker: AtomicBool,
    /// The kind of the next order that fails, with the code of the failure. Each fails once.
    failures: Mutex<Vec<(&'static str, &'static str)>>,
}

impl InstanceHost {
    const fn new(docker: bool) -> Self {
        Self {
            docker: AtomicBool::new(docker),
            failures: Mutex::new(Vec::new()),
        }
    }

    fn fail(&self, kind: &'static str, code: &'static str) {
        self.failures.lock().unwrap().push((kind, code));
    }
}

/// A fleet whose nodes host Instances, where Docker comes and goes and orders fail as `node` says.
fn instance_host(node: &'static InstanceHost) -> Application {
    crate::app::testing_mcp_with(move |state| {
        state.node_http_address = Some((SERVING_IP, 8080).into());
        let agent = Agent::new(move |kind, params| {
            let mut failures = node.failures.lock().unwrap();
            if let Some(at) = failures.iter().position(|(failing, _)| *failing == kind) {
                let (_, code) = failures.remove(at);
                return Err(orbit_proto::ActionError::coded(code, "synthetic failure"));
            }
            let docker = node.docker.load(Ordering::Relaxed);
            match kind {
                action::PROCESS_CREATE | action::PROCESS_START => Ok(json!({"state": "running"})),
                action::PROCESS_STOP => Ok(json!({"state": "exited"})),
                action::PROCESS_UPDATE => {
                    let state = if params["start"] == true {
                        "running"
                    } else {
                        "exited"
                    };
                    Ok(json!({"outcome": "applied", "state": state}))
                }
                rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
                rpc::kind::DOCKER_AVAILABLE => Ok(json!(docker)),
                action::METRICS_EXPORTER_CONVERGE => Ok(json!({
                    "docker_available": docker,
                    "caddy_metrics_configured": !params["caddy_metrics"].is_null(),
                })),
                action::METRICS_CADDY_CONFIGURE => Ok(json!({
                    "caddy_metrics_configured": !params["caddy_metrics"].is_null(),
                })),
                _ => Ok(json!({})),
            }
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

/// What cAdvisor says of itself before anything else.
const CADVISOR_TEXT: &str =
    "# TYPE cadvisor_version_info gauge\ncadvisor_version_info{cadvisorVersion=\"v0.60.5\"} 1\n";

/// Serves the metrics of a node_exporter on `port` of `ip`, or on a free one.
async fn listen(ip: Ipv4Addr, port: u16) -> (u16, JoinHandle<()>) {
    listen_with(ip, port, METRICS_TEXT).await
}

/// Serves the metrics of a cAdvisor on `port` of `ip`.
async fn listen_cadvisor(ip: Ipv4Addr, port: u16) -> JoinHandle<()> {
    listen_with(ip, port, CADVISOR_TEXT).await.1
}

async fn listen_with(ip: Ipv4Addr, port: u16, text: &'static str) -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind((ip, port)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let answer = move || async move { ([(header::CONTENT_TYPE, "text/plain")], text) };
    let router = Router::new().route("/metrics", get(answer));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (port, server)
}

/// The orders `node` got since `from`, as kinds, without the calls that only read.
async fn kinds_since(app: &Application, node: &str, from: usize) -> Vec<String> {
    let reads = [
        rpc::kind::DOCKER_PROCESS_STATE,
        rpc::kind::DOCKER_AVAILABLE,
        rpc::kind::CADDY_METRICS_DISCOVERY,
    ];
    let runs = state(app).await.bus.agent().unwrap().runs();
    let runs = runs[from..]
        .iter()
        .filter(|run| run.node == node && !reads.contains(&run.kind.as_str()));
    runs.map(|run| run.kind.clone()).collect()
}

async fn all_orders(app: &Application) -> usize {
    state(app).await.bus.agent().unwrap().runs().len()
}

/// The groups of job `cadvisor` that Prometheus finds on `EXPORTER`.
async fn cadvisor_targets(app: &Application) -> Vec<Value> {
    let groups = app.get(DISCOVERY).with_ip(NODE_IP).await.json();
    let groups = groups.as_array().unwrap().iter();
    let ours = groups.filter(|group| {
        group["labels"]["node"] == EXPORTER && group["labels"]["job"] == "cadvisor"
    });
    ours.cloned().collect()
}

/// The target of the native cAdvisor on `ip`: its series carry the port of the one in Docker.
fn native_target(ip: Ipv4Addr) -> Value {
    json!({
        "targets": [format!("{ip}:19104")],
        "labels": {"job": "cadvisor", "node": EXPORTER, "instance": format!("{ip}:19102"), "__orbit_reads_instances": "true"},
    })
}

/// The target of the cAdvisor in Docker on `ip`, which reads Instances.
fn docker_target(ip: Ipv4Addr) -> Value {
    let mut target = plain_docker_target(ip);
    target["labels"]["__orbit_reads_instances"] = json!("true");
    target
}

/// The same on a node that hosts none.
fn plain_docker_target(ip: Ipv4Addr) -> Value {
    json!({"targets": [format!("{ip}:19102")], "labels": {"job": "cadvisor", "node": EXPORTER}})
}

/// The Process on `node` whose name starts with `name`.
async fn metrics_process(node: &str, name: &str) -> Option<db::processes::Process> {
    let owner = db::processes::Owner::Node(node.into());
    let processes = db::processes::list_processes(&owner, None, 10)
        .await
        .unwrap();
    processes.into_iter().find(|p| p.name.starts_with(name))
}

static WITHOUT_DOCKER: InstanceHost = InstanceHost::new(false);

fn without_docker() -> Application {
    instance_host(&WITHOUT_DOCKER)
}

/// An Incus host without Docker is measured too. Instances that come, change and go are none of the exporter's business.
#[laravel::test(app = without_docker)]
async fn an_instance_host_without_docker_gets_a_native_cadvisor(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 31);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    strict_node(&*state(&app).await, EXPORTER).await;
    let (port, _unit) = listen(IP, 0).await;
    let enable = json!({"port": port});

    // It does not come up: the Operation says so, and Prometheus shows the target as down.
    WITHOUT_DOCKER.fail(
        action::METRICS_CADVISOR_CONVERGE,
        "metrics.cadvisor_not_ready",
    );
    let failed = refused_exporter(&app, enable.clone()).await;
    assert_eq!(
        failed.error_code.as_deref(),
        Some("metrics.exporter_action_failed")
    );
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.mode", "host")
        .assert_json_path("data.exporters.0.node_exporter", "running")
        .assert_json_path("data.exporters.0.cadvisor", "stopped");

    let native = listen_cadvisor(IP, 19104).await;
    enrolled_exporter(&app, enable.clone()).await;
    let runs = state(&app).await.bus.agent().unwrap().runs();
    let order = runs
        .iter()
        .rfind(|run| run.kind == action::METRICS_CADVISOR_CONVERGE)
        .unwrap();
    assert_eq!(order.node, EXPORTER);
    assert_eq!(order.params, json!({"wireguard_ip": IP, "port": 19104}));
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.cadvisor", "running");
    assert!(metrics_process(EXPORTER, "metrics-").await.is_none());
    // The same readers as any other exporter has.
    orbit_hub_core::firewall::exposures::refresh(&*state(&app).await).await;
    let readers = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let open = metrics_exposures(state(&app).await.bus.agent().unwrap());
    assert!(
        open.contains(&("cadvisor-19104-tcp-wireguard".to_owned(), readers)),
        "{open:?}"
    );
    assert!(!open.iter().any(|(name, _)| name.contains("19102")));

    // Nobody can register what listens there as an external exporter.
    let taken = refused_exporter(&app, json!({"mode": "external", "port": 19104})).await;
    assert_eq!(
        taken.error_code.as_deref(),
        Some("metrics.exporter_port_managed")
    );

    db::sql(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
        VALUES (42, 'Site', 'site', 'site', 'laravel', 'public', ?1, ?1)",
    )
    .unwrap()
    .bind(db::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
    let before = all_orders(&app).await;
    for change in [
        "INSERT INTO instances (id, project_id, node, name, status, address, power, created_at, updated_at)
            SELECT 57, 42, id, 'one', 'active', '10.253.0.8', 'awake', '2026-01-01', '2026-01-01' FROM nodes WHERE name = 'app-dev'",
        "UPDATE instances SET name = 'two' WHERE id = 57",
        "UPDATE instances SET power = 'asleep' WHERE id = 57",
        "UPDATE instances SET node = (SELECT id FROM nodes WHERE name = 'services') WHERE id = 57",
        "DELETE FROM instances WHERE id = 57",
    ] {
        db::sql(change).unwrap().statement().await.unwrap();
        assert_eq!(cadvisor_targets(&app).await, [native_target(IP)], "{change}");
    }
    assert_eq!(
        kinds_since(&app, EXPORTER, before).await,
        Vec::<String>::new()
    );

    // A converged node stays enrolled, and a disabled one gets nothing back by itself.
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
    assert_eq!(orders(&app, action::METRICS_CADVISOR_REMOVE).await, 1);
    assert_eq!(cadvisor_targets(&app).await, Vec::<Value>::new());
    let before = all_orders(&app).await;
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(all_orders(&app).await, before);
    native.abort();
}

static DOCKER_LATER: InstanceHost = InstanceHost::new(false);

fn docker_later() -> Application {
    instance_host(&DOCKER_LATER)
}

/// Docker comes to a node with a native cAdvisor. Until the one in Docker answers, the native one serves.
#[laravel::test(app = docker_later)]
async fn a_native_cadvisor_serves_until_the_one_in_docker_answers(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 32);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let (port, _unit) = listen(IP, 0).await;
    let _native = listen_cadvisor(IP, 19104).await;
    let host = json!({"port": port});
    enrolled_exporter(&app, host.clone()).await;
    DOCKER_LATER.docker.store(true, Ordering::Relaxed);

    let still_native = async || {
        assert_eq!(orders(&app, action::METRICS_CADVISOR_REMOVE).await, 0);
        assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "host")
            .assert_json_path("data.exporters.0.cadvisor", "running");
    };
    // The image does not come, for host mode, for Docker mode and for a node that converges by itself.
    for body in [host.clone(), json!({"mode": "docker"})] {
        DOCKER_LATER.fail(action::PROCESS_CREATE, "process.converge_failed");
        refused_exporter(&app, body).await;
        still_native().await;
    }
    DOCKER_LATER.fail(action::PROCESS_CREATE, "process.converge_failed");
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    still_native().await;

    // Its container runs, and nothing answers yet.
    let creates = orders(&app, action::PROCESS_CREATE).await;
    let put = app.request(Method::PUT, EXPORTERS).json(host.clone()).await;
    let switch = accepted(&put);
    tokio::time::timeout(Duration::from_secs(4), async {
        while metrics_process(EXPORTER, "metrics-cadvisor-")
            .await
            .is_none_or(|process| process.status != "active")
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(orders(&app, action::PROCESS_CREATE).await, creates + 1);
    still_native().await;
    let _docker = listen_cadvisor(IP, 19102).await;
    settled(&app, &switch, "metrics.exporter_enable").await;
    assert_eq!(orders(&app, action::METRICS_CADVISOR_REMOVE).await, 1);
    assert_eq!(cadvisor_targets(&app).await, [docker_target(IP)]);

    // A repeat changes no cAdvisor.
    let before = all_orders(&app).await;
    enrolled_exporter(&app, host.clone()).await;
    assert_eq!(
        kinds_since(&app, EXPORTER, before).await,
        [action::METRICS_EXPORTER_CONVERGE]
    );

    // A container of an earlier release that comes back with Docker reads no Instances. It has to before the native one goes, also
    // when the node converges by itself.
    let cadvisor = metrics_process(EXPORTER, "metrics-cadvisor-")
        .await
        .unwrap();
    let mut earlier = cadvisor.spec.clone();
    let arguments = earlier["startup"]["command"].as_array_mut().unwrap();
    assert_eq!(
        arguments.pop().unwrap(),
        "--raw_cgroup_prefix_whitelist=/lxc.payload."
    );
    db::processes::set_spec(cadvisor.id, &earlier, Utc::now())
        .await
        .unwrap();
    db::sql("UPDATE metrics_exporters SET native_cadvisor_port = 19104")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let before = all_orders(&app).await;
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(
        kinds_since(&app, EXPORTER, before).await,
        [
            action::METRICS_EXPORTER_CONVERGE,
            action::PROCESS_UPDATE,
            action::METRICS_CADVISOR_REMOVE
        ]
    );
    let removed = orders(&app, action::METRICS_CADVISOR_REMOVE).await;

    // Docker goes, and comes back while the node changes to Docker mode. The native one makes way there as well.
    DOCKER_LATER.docker.store(false, Ordering::Relaxed);
    enrolled_exporter(&app, host).await;
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    DOCKER_LATER.docker.store(true, Ordering::Relaxed);
    enrolled_exporter(&app, json!({"mode": "docker"})).await;
    assert_eq!(
        orders(&app, action::METRICS_CADVISOR_REMOVE).await,
        removed + 1
    );
    assert_eq!(cadvisor_targets(&app).await, [docker_target(IP)]);
}

static WITHOUT_INSTANCES: InstanceHost = InstanceHost::new(false);

fn without_instances() -> Application {
    instance_host(&WITHOUT_INSTANCES)
}

/// A node that hosts no Instances has what it had: node_exporter alone without Docker, and with it cAdvisor for its containers.
#[laravel::test(app = without_instances)]
async fn a_node_without_instances_keeps_its_exporters(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 33);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = tool(&app, "metrics-enable", json!({"node": NODE})).await;
    settled(&app, &stack["operation"], "metrics.enable").await;
    let (port, _unit) = listen(IP, 0).await;
    let enable = json!({"port": port});
    let role = |status| db::set_role(EXPORTER, "app-dev", status, Utc::now());

    role("failed").await.unwrap();
    let before = all_orders(&app).await;
    enrolled_exporter(&app, enable.clone()).await;
    assert_eq!(
        kinds_since(&app, EXPORTER, before).await,
        [action::METRICS_EXPORTER_CONVERGE]
    );
    assert_eq!(cadvisor_targets(&app).await, Vec::<Value>::new());
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.node_exporter", "running")
        .assert_json_path("data.exporters.0.cadvisor", "missing");

    // Once it hosts Instances the next convergence measures them, and it stops when the node no longer does.
    role("active").await.unwrap();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    role("failed").await.unwrap();
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(orders(&app, action::METRICS_CADVISOR_REMOVE).await, 1);
    assert_eq!(cadvisor_targets(&app).await, Vec::<Value>::new());

    WITHOUT_INSTANCES.docker.store(true, Ordering::Relaxed);
    enrolled_exporter(&app, enable).await;
    let cadvisor = metrics_process(EXPORTER, "metrics-cadvisor-")
        .await
        .unwrap();
    let arguments = cadvisor.spec["startup"]["command"].as_array().unwrap();
    assert_eq!(arguments.last().unwrap(), "--docker_only=true");
    assert_eq!(cadvisor_targets(&app).await, [plain_docker_target(IP)]);
}

type Spec = serde_json::Map<String, Value>;

const PROMETHEUS_YML: &str = "/etc/prometheus/prometheus.yml";

/// The stored spec of `prometheus` as a release without the scrape rule wrote it.
fn earlier_prometheus(prometheus: &db::processes::Process) -> Spec {
    let mut spec = prometheus.spec.clone();
    let startup = spec["startup"].as_object_mut().unwrap();
    startup.remove("check_command");
    startup["files"][PROMETHEUS_YML] = json!(format!(
        "scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://{SERVING_IP}:8080{DISCOVERY}\n        refresh_interval: 30s\n"
    ));
    spec
}

/// The stored spec of `cadvisor` as a release that read every cgroup wrote it.
fn earlier_cadvisor(cadvisor: &db::processes::Process) -> Spec {
    let mut spec = cadvisor.spec.clone();
    let startup = spec["startup"].as_object_mut().unwrap();
    startup.remove("healthcheck_command").unwrap();
    startup["command"].as_array_mut().unwrap().truncate(4);
    spec
}

static LEGACY: InstanceHost = InstanceHost::new(true);

fn legacy_fleet() -> Application {
    instance_host(&LEGACY)
}

/// The Prometheus and the cAdvisor of an earlier release go one after the other, and each stays when its successor cannot come.
#[laravel::test(app = legacy_fleet)]
async fn an_earlier_release_converges_in_steps_that_keep_what_works(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 34);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let deploy = async || {
        let stack = app.post(METRICS).json(json!({"node": NODE})).await;
        accepted(&stack)
    };
    settled(&app, &deploy().await, "metrics.enable").await;
    let (port, _unit) = listen(IP, 0).await;
    let enable = json!({"port": port});
    enrolled_exporter(&app, enable.clone()).await;

    let prometheus = metrics_process(NODE, "metrics-prometheus-").await.unwrap();
    let cadvisor = metrics_process(EXPORTER, "metrics-cadvisor-")
        .await
        .unwrap();
    let old_prometheus = earlier_prometheus(&prometheus);
    let old_cadvisor = earlier_cadvisor(&cadvisor);
    for (process, spec) in [(&prometheus, &old_prometheus), (&cadvisor, &old_cadvisor)] {
        db::processes::set_spec(process.id, spec, Utc::now())
            .await
            .unwrap();
    }
    // Both run and serve, each with the given spec.
    let runs = async |prometheus_spec, cadvisor_spec| {
        for (id, spec) in [
            (prometheus.id, prometheus_spec),
            (cadvisor.id, cadvisor_spec),
        ] {
            let process = db::processes::get_process(id).await.unwrap().unwrap();
            assert_eq!(process.status, "active");
            assert_eq!(&process.spec, spec);
        }
        assert_eq!(cadvisor_targets(&app).await, [docker_target(IP)]);
        app.get(CREDENTIALS).await.assert_ok();
    };
    let changes = async |from: usize| {
        let all = state(&app).await.bus.agent().unwrap().runs();
        let changes = all[from..].iter().filter(|run| {
            [
                action::PROCESS_UPDATE,
                action::PROCESS_CREATE,
                action::PROCESS_DESTROY,
            ]
            .contains(&run.kind.as_str())
        });
        changes
            .map(|run| (run.kind.clone(), run.params["process_id"].as_i64().unwrap()))
            .collect::<Vec<_>>()
    };
    let update = |process: &db::processes::Process| (action::PROCESS_UPDATE.to_owned(), process.id);

    // Prometheus refuses the configuration, so the exporter that would need it does not change.
    let before = all_orders(&app).await;
    LEGACY.fail(action::PROCESS_UPDATE, "process.invalid");
    let failed = refused_exporter(&app, enable.clone()).await;
    assert_eq!(failed.error_code.as_deref(), Some("metrics.child_failed"));
    assert_eq!(changes(before).await, [update(&prometheus)]);
    let all = state(&app).await.bus.agent().unwrap().runs();
    let order = all.iter().rfind(|run| run.kind == action::PROCESS_UPDATE);
    assert_eq!(
        order.unwrap().params["startup"]["check_command"],
        json!([
            "/bin/promtool",
            "check",
            "config",
            "/etc/prometheus/prometheus.yml"
        ])
    );
    runs(&old_prometheus, &old_cadvisor).await;

    // The same through `metrics.enable`, which leaves Grafana open.
    LEGACY.fail(action::PROCESS_UPDATE, "process.invalid");
    let failed = deploy().await;
    assert_eq!(
        outcome(&app, &failed, "metrics.enable").await,
        OperationStatus::Failed
    );
    runs(&old_prometheus, &old_cadvisor).await;
    settled(&app, &deploy().await, "metrics.enable").await;
    runs(&prometheus.spec, &old_cadvisor).await;

    // Then the image of cAdvisor does not come.
    let before = all_orders(&app).await;
    LEGACY.fail(action::PROCESS_UPDATE, "process.invalid");
    refused_exporter(&app, enable.clone()).await;
    assert_eq!(changes(before).await, [update(&cadvisor)]);
    runs(&prometheus.spec, &old_cadvisor).await;

    enrolled_exporter(&app, enable.clone()).await;
    runs(&prometheus.spec, &cadvisor.spec).await;
    let before = all_orders(&app).await;
    enrolled_exporter(&app, enable.clone()).await;
    settled(&app, &deploy().await, "metrics.enable").await;
    assert_eq!(changes(before).await, []);

    // One enable takes a node from an earlier release the whole way, Prometheus first.
    for (process, spec) in [(&prometheus, &old_prometheus), (&cadvisor, &old_cadvisor)] {
        db::processes::set_spec(process.id, spec, Utc::now())
            .await
            .unwrap();
    }
    enrolled_exporter(&app, enable).await;
    assert_eq!(
        changes(before).await,
        [update(&prometheus), update(&cadvisor)]
    );
    runs(&prometheus.spec, &cadvisor.spec).await;
}

/// A fleet with Metrics on `NODE` and a host exporter with cAdvisor on `EXPORTER` at `ip`, both as an earlier release left them.
/// Answers the two Processes with the specs they had before that, and the body that enables the exporter.
async fn earlier_fleet(
    app: &Application,
    ip: Ipv4Addr,
) -> (db::processes::Process, db::processes::Process, Value) {
    seed_metrics_node(app).await;
    seed_node(app, EXPORTER, ip).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(app, &accepted(&stack), "metrics.enable").await;
    let (port, _unit) = listen(ip, 0).await;
    let enable = json!({"port": port});
    enrolled_exporter(app, enable.clone()).await;
    let prometheus = metrics_process(NODE, "metrics-prometheus-").await.unwrap();
    let cadvisor = metrics_process(EXPORTER, "metrics-cadvisor-")
        .await
        .unwrap();
    for (process, spec) in [
        (&prometheus, earlier_prometheus(&prometheus)),
        (&cadvisor, earlier_cadvisor(&cadvisor)),
    ] {
        db::processes::set_spec(process.id, &spec, Utc::now())
            .await
            .unwrap();
    }
    (prometheus, cadvisor, enable)
}

async fn spec_of(process: &db::processes::Process) -> Spec {
    let process = db::processes::get_process(process.id).await.unwrap();
    process.unwrap().spec
}

/// The orders since `from` that change a container, in order.
async fn container_orders(app: &Application, from: usize) -> Vec<(String, i64)> {
    let runs = state(app).await.bus.agent().unwrap().runs();
    let changes = [
        action::PROCESS_UPDATE,
        action::PROCESS_CREATE,
        action::PROCESS_DESTROY,
        action::PROCESS_START,
        action::PROCESS_STOP,
    ];
    let runs = runs[from..]
        .iter()
        .filter(|run| changes.contains(&run.kind.as_str()));
    runs.map(|run| (run.kind.clone(), run.params["process_id"].as_i64().unwrap()))
        .collect()
}

static HUB_FIRST: InstanceHost = InstanceHost::new(true);

fn hub_first() -> Application {
    instance_host(&HUB_FIRST)
}

/// The Hub is updated before the agents. An agent that would drop the check of the configuration gets no configuration.
#[laravel::test(app = hub_first)]
async fn an_agent_that_cannot_check_a_configuration_replaces_no_prometheus(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    let (prometheus, cadvisor, enable) = earlier_fleet(&app, Ipv4Addr::new(127, 0, 0, 35)).await;
    let state = state(&app).await;
    let before: Vec<_> = orbit_proto::CAPABILITIES
        .iter()
        .copied()
        .filter(|capability| !capability.contains("check"))
        .collect();
    let deploy = async || accepted(&app.post(METRICS).json(json!({"node": NODE})).await);

    // It says what it can do, or has not reported since the Hub started.
    for capabilities in [before.as_slice(), &[]] {
        reports(&state, NODE, capabilities);
        let from = all_orders(&app).await;
        let refused = refused_exporter(&app, enable.clone()).await;
        assert_eq!(
            refused.error_code.as_deref(),
            Some("process.startup_check_unsupported")
        );
        assert!(refused.error.unwrap().contains(NODE));
        let deployed = deploy().await;
        assert_eq!(
            outcome(&app, &deployed, "metrics.enable").await,
            OperationStatus::Failed
        );
        assert_eq!(container_orders(&app, from).await, []);
        assert_eq!(spec_of(&prometheus).await, earlier_prometheus(&prometheus));
        assert_eq!(spec_of(&cadvisor).await, earlier_cadvisor(&cadvisor));
        app.get(CREDENTIALS).await.assert_ok();
    }

    reports(&state, NODE, orbit_proto::CAPABILITIES);
    let from = all_orders(&app).await;
    enrolled_exporter(&app, enable).await;
    let update = |process: &db::processes::Process| (action::PROCESS_UPDATE.to_owned(), process.id);
    assert_eq!(
        container_orders(&app, from).await,
        [update(&prometheus), update(&cadvisor)]
    );
    assert_eq!(spec_of(&prometheus).await, prometheus.spec);
    assert_eq!(spec_of(&cadvisor).await, cadvisor.spec);
}

static AT_REST: InstanceHost = InstanceHost::new(true);

fn at_rest() -> Application {
    instance_host(&AT_REST)
}

/// Somebody stopped Prometheus. It stays so, and has the rule by the time that they start it again.
#[laravel::test(app = at_rest)]
async fn a_stopped_prometheus_gets_the_rule_before_an_exporter_needs_it(app: Application) {
    let _grafana = Grafana::start(&app, false).await;
    let (prometheus, cadvisor, enable) = earlier_fleet(&app, Ipv4Addr::new(127, 0, 0, 36)).await;
    let control = async |verb: &str| {
        let path = format!("/api/v1/processes/{}/{verb}", prometheus.id);
        let kind = format!("process.{verb}");
        settled(&app, &accepted(&app.post(&path).await), &kind).await;
    };
    let at_rest = async || {
        let process = db::processes::get_process(prometheus.id).await.unwrap();
        let process = process.unwrap();
        assert_eq!(
            (
                process.status.as_str(),
                process.desired_state.as_str(),
                process.runtime_status.as_deref()
            ),
            ("active", "stopped", Some("exited"))
        );
    };
    control("stop").await;
    at_rest().await;

    // Where the rule cannot come, the exporter does not change either.
    let from = all_orders(&app).await;
    AT_REST.fail(action::PROCESS_UPDATE, "process.invalid");
    refused_exporter(&app, enable.clone()).await;
    let update = |process: &db::processes::Process| (action::PROCESS_UPDATE.to_owned(), process.id);
    assert_eq!(container_orders(&app, from).await, [update(&prometheus)]);
    assert_eq!(spec_of(&cadvisor).await, earlier_cadvisor(&cadvisor));
    at_rest().await;

    let from = all_orders(&app).await;
    enrolled_exporter(&app, enable.clone()).await;
    assert_eq!(
        container_orders(&app, from).await,
        [update(&prometheus), update(&cadvisor)]
    );
    let runs = state(&app).await.bus.agent().unwrap().runs();
    let staged = runs[from..]
        .iter()
        .find(|run| run.kind == action::PROCESS_UPDATE)
        .unwrap();
    assert_eq!(staged.params["start"], false);
    assert_eq!(spec_of(&prometheus).await, prometheus.spec);
    at_rest().await;

    let from = all_orders(&app).await;
    enrolled_exporter(&app, enable).await;
    assert_eq!(container_orders(&app, from).await, []);
    control("start").await;
    assert_eq!(
        container_orders(&app, from).await,
        [(action::PROCESS_START.to_owned(), prometheus.id)]
    );
    assert_eq!(spec_of(&prometheus).await, prometheus.spec);
}

/// A rule of `relabel_configs` or `metric_relabel_configs`.
struct Rule {
    labels: Vec<String>,
    whole: regex::Regex,
    /// `keep`, `drop`, or the default `replace` with the label it sets and the value.
    action: String,
    sets: (String, String),
}

/// The jobs of `prometheus.yml` as Orbit writes it: what each does to a target, and to a sample.
fn scrape_jobs(config: &str) -> Vec<(Vec<Rule>, Vec<Rule>)> {
    let rules = |job: &str, list: &str| -> Vec<Rule> {
        let Some((_, rest)) = job.split_once(&format!("\n    {list}:\n")) else {
            return Vec::new();
        };
        let own = rest.lines().take_while(|line| line.starts_with("      "));
        let own = own.collect::<Vec<_>>().join("\n");
        let field = |rule: &str, name: &str| {
            let line = rule.lines().find_map(|line| line.trim().strip_prefix(name));
            line.map(|value| value.trim().trim_matches('\'').to_owned())
        };
        let rule = |rule: &str| {
            let labels = field(rule, "source_labels:").unwrap();
            let labels = labels.trim_matches(['[', ']']).split(", ");
            Rule {
                labels: labels.map(str::to_owned).collect(),
                whole: regex::Regex::new(&format!("^(?s:{})$", field(rule, "regex:").unwrap()))
                    .unwrap(),
                action: field(rule, "action:").unwrap_or_else(|| "replace".into()),
                sets: (
                    field(rule, "target_label:").unwrap_or_default(),
                    field(rule, "replacement:").unwrap_or_default(),
                ),
            }
        };
        let own = own.split("      - ").filter(|rule| !rule.is_empty());
        own.map(rule).collect()
    };
    let jobs = config.split("  - job_name: ").skip(1);
    jobs.map(|job| {
        (
            rules(job, "relabel_configs"),
            rules(job, "metric_relabel_configs"),
        )
    })
    .collect()
}

type Labels = std::collections::BTreeMap<String, String>;

/// `labels` after `rules`, unless one of them drops it.
fn relabel(rules: &[Rule], mut labels: Labels) -> Option<Labels> {
    for rule in rules {
        let value = |name: &String| labels.get(name).cloned().unwrap_or_default();
        let joined = rule.labels.iter().map(value).collect::<Vec<_>>().join(";");
        let matches = rule.whole.is_match(&joined);
        match rule.action.as_str() {
            "keep" if !matches => return None,
            "drop" if matches => return None,
            "keep" | "drop" => {}
            "replace" if matches => {
                let (name, value) = rule.sets.clone();
                labels.insert(name, value);
                labels.retain(|_, value| !value.is_empty());
            }
            "replace" => {}
            other => panic!("unknown action {other}"),
        }
    }
    Some(labels)
}

/// What the Prometheus on record stores when every target of `job` that it discovers on `EXPORTER` answers `text`.
async fn stores(app: &Application, job: &str, text: &str) -> Vec<Labels> {
    let prometheus = metrics_process(NODE, "metrics-prometheus-").await.unwrap();
    let config = prometheus.spec["startup"]["files"][PROMETHEUS_YML]
        .as_str()
        .unwrap();
    let label = regex::Regex::new(r#"([a-z_]+)="([^"]*)""#).unwrap();
    let mut stored = Vec::new();
    for group in app
        .get(DISCOVERY)
        .with_ip(NODE_IP)
        .await
        .json()
        .as_array()
        .unwrap()
    {
        let target: Labels = serde_json::from_value(group["labels"].clone()).unwrap();
        if target["job"] != job || target.get("node").is_none_or(|node| node != EXPORTER) {
            continue;
        }
        for (targets, samples) in scrape_jobs(config) {
            let Some(target) = relabel(&targets, target.clone()) else {
                continue;
            };
            for line in text.lines().filter(|line| !line.starts_with('#')) {
                let end = line.find(['{', ' ']).unwrap();
                // Labels of a target that start with two underscores are gone by the time of the scrape.
                let lasting = target.clone().into_iter();
                let mut sample: Labels = lasting
                    .filter(|(name, _)| !name.starts_with("__"))
                    .collect();
                sample.insert("__name__".into(), line[..end].into());
                let read = label.captures_iter(&line[end..]);
                sample.extend(read.map(|found| (found[1].to_owned(), found[2].to_owned())));
                stored.extend(relabel(&samples, sample));
            }
        }
    }
    stored
}

static MIXED: InstanceHost = InstanceHost::new(true);

fn mixed_fleet() -> Application {
    instance_host(&MIXED)
}

/// The rule is for nodes that host Instances. Any other node with Docker keeps every sample that it had, as it was.
#[laravel::test(app = mixed_fleet)]
async fn only_nodes_with_instances_lose_samples_to_the_rule(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 37);
    const SAMPLE: &str = include_str!("../../../ext-metrics/src/scrape/cadvisor.prom");
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    let (port, _unit) = listen(IP, 0).await;
    let role = |status| db::set_role(EXPORTER, "app-dev", status, Utc::now());
    let prometheus = metrics_process(NODE, "metrics-prometheus-").await.unwrap();
    let use_config = async |spec: Spec| {
        db::processes::set_spec(prometheus.id, &spec, Utc::now())
            .await
            .unwrap();
    };

    for body in [json!({"port": port}), json!({"mode": "docker"})] {
        role("failed").await.unwrap();
        enrolled_exporter(&app, body.clone()).await;
        use_config(earlier_prometheus(&prometheus)).await;
        let before = stores(&app, "cadvisor", SAMPLE).await;
        assert_eq!(
            before.len(),
            SAMPLE.lines().filter(|line| !line.starts_with('#')).count()
        );
        use_config(prometheus.spec.clone()).await;
        assert_eq!(stores(&app, "cadvisor", SAMPLE).await, before, "{body}");

        role("active").await.unwrap();
        enrolled_exporter(&app, body.clone()).await;
        let kept = stores(&app, "cadvisor", SAMPLE).await;
        assert_eq!(kept.len(), 26, "{body}");
        // Each is one from before, without a label more.
        assert!(kept.iter().all(|sample| before.contains(sample)), "{body}");
        assert!(kept.iter().all(|sample| {
            sample
                .get("id")
                .is_none_or(|id| id.matches('/').count() == 1 || id.contains("docker"))
        }));
        // The other exporter of the same node keeps everything.
        let node = stores(&app, "node_exporter", SAMPLE).await;
        assert_eq!(node.len(), before.len(), "{body}");

        // What cAdvisor reads counts, and that outlasts a role that fails for a while.
        role("failed").await.unwrap();
        assert_eq!(stores(&app, "cadvisor", SAMPLE).await, kept, "{body}");
    }
}

static CUSTOM_PORT: InstanceHost = InstanceHost::new(false);

fn custom_port() -> Application {
    instance_host(&CUSTOM_PORT)
}

/// A node_exporter can have been on any port before a native cAdvisor needed one.
#[laravel::test(app = custom_port)]
async fn a_native_cadvisor_leaves_node_exporter_its_port(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 38);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    let role = |status| db::set_role(EXPORTER, "app-dev", status, Utc::now());
    let targets = async || {
        let groups = app.get(DISCOVERY).with_ip(NODE_IP).await.json();
        let groups = groups.as_array().unwrap().iter();
        let ours = groups.filter(|group| group["labels"]["node"] == EXPORTER);
        let ours = ours.filter(|group| group["labels"]["job"] != "caddy");
        ours.map(|group| {
            let job = group["labels"]["job"].as_str().unwrap();
            format!("{job} {}", group["targets"][0].as_str().unwrap())
        })
        .collect::<Vec<_>>()
    };
    let cadvisor = async |expected: &str| {
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.node_exporter", "running")
            .assert_json_path("data.exporters.0.cadvisor", expected);
    };

    // The selection of an earlier release, on a node that hosts no Instances: it stays as it is, however often it is asked for.
    role("failed").await.unwrap();
    let (other, _other) = listen(IP, 0).await;
    enrolled_exporter(&app, json!({"port": other})).await;
    db::sql("UPDATE metrics_exporters SET port = 19104")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let (_, _unit) = listen(IP, 19104).await;
    let custom = json!({"port": 19104});
    for _ in 0..2 {
        enrolled_exporter(&app, custom.clone()).await;
        orbit_hub_core::extensions::node_converged(EXPORTER).await;
        assert_eq!(targets().await, [format!("node_exporter {IP}:19104")]);
        cadvisor("missing").await;
    }

    // With Instances, cAdvisor gets a port of its own, by itself and when asked.
    role("active").await.unwrap();
    let both = [
        format!("node_exporter {IP}:19104"),
        format!("cadvisor {IP}:19105"),
    ];
    orbit_hub_core::extensions::node_converged(EXPORTER).await;
    assert_eq!(targets().await, both);
    cadvisor("stopped").await;
    enrolled_exporter(&app, custom.clone()).await;
    assert_eq!(targets().await, both);
    let runs = state(&app).await.bus.agent().unwrap().runs();
    let native = runs
        .iter()
        .rfind(|run| run.kind == action::METRICS_CADVISOR_CONVERGE)
        .unwrap();
    assert_eq!(native.params, json!({"wireguard_ip": IP, "port": 19105}));

    // Something that is no cAdvisor does not pass for one.
    let (_, impostor) = listen(IP, 19105).await;
    cadvisor("stopped").await;
    impostor.abort();
    assert!(impostor.await.unwrap_err().is_cancelled());
    let native = listen_cadvisor(IP, 19105).await;
    cadvisor("running").await;

    // cAdvisor stays where it is when node_exporter leaves for another port, and makes way when node_exporter comes to its own.
    enrolled_exporter(&app, json!({"port": other})).await;
    assert_eq!(
        targets().await,
        [
            format!("node_exporter {IP}:{other}"),
            format!("cadvisor {IP}:19105")
        ]
    );
    native.abort();
    assert!(native.await.unwrap_err().is_cancelled());
    let (_, _unit) = listen(IP, 19105).await;
    let from = all_orders(&app).await;
    enrolled_exporter(&app, json!({"port": 19105})).await;
    assert_eq!(
        kinds_since(&app, EXPORTER, from).await,
        [
            action::METRICS_CADVISOR_CONVERGE,
            action::METRICS_EXPORTER_CONVERGE
        ]
    );
    assert_eq!(
        targets().await,
        [
            format!("node_exporter {IP}:19105"),
            format!("cadvisor {IP}:19104")
        ]
    );
}

/// Sends `body` to the exporter of `EXPORTER` and loses the agent's answer to its next order of `kind`. Meanwhile `node` does on
/// the node what the test says the agent did with the order. Answers the failed Operation.
async fn enable_unheard<T>(
    app: &Application,
    body: Value,
    kind: &'static str,
    node: impl AsyncFnOnce() -> T,
) -> (db::Operation, T) {
    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    let nth = agent.runs().iter().filter(|run| run.kind == kind).count() + 1;
    agent.hold_nth_kind(kind, nth);
    let put = app.request(Method::PUT, EXPORTERS).json(body).await;
    let operation = accepted(&put);
    agent.wait_for_held_receipt().await;
    let done = node().await;
    let order = agent
        .runs()
        .iter()
        .rfind(|run| run.kind == kind)
        .unwrap()
        .order
        .clone();
    assert!(state.bus.lose_order_reply(&order));
    agent.hold(false);
    let status = outcome(app, &operation, "metrics.exporter_enable").await;
    assert_eq!(status, OperationStatus::Failed);
    let id = operation["id"].as_str().unwrap().parse().unwrap();
    (db::get_operation(id).await.unwrap().unwrap(), done)
}

async fn gone(server: JoinHandle<()>) {
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

/// The ports of cAdvisor that `EXPORTER` opens to its readers.
async fn open_cadvisor_ports(app: &Application) -> Vec<u16> {
    let state = state(app).await;
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let readers = vec![SERVING_IP.to_string(), NODE_IP.to_string()];
    let open = metrics_exposures(state.bus.agent().unwrap()).into_iter();
    open.filter_map(|(name, admits)| {
        let port = name.strip_prefix("cadvisor-")?.split('-').next()?;
        assert_eq!(admits, readers, "{name}");
        port.parse().ok()
    })
    .collect()
}

static UNHEARD_MOVE: InstanceHost = InstanceHost::new(false);

fn unheard_move() -> Application {
    instance_host(&UNHEARD_MOVE)
}

/// node_exporter goes to the port of the native cAdvisor, which moves first. The Hub never hears whether it did. Prometheus, the
/// readers' access and the status follow the cAdvisor that serves, wherever that is, and nobody has to ask again.
#[laravel::test(app = unheard_move)]
async fn a_native_cadvisor_is_found_after_a_move_that_nobody_heard_of(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 39);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    strict_node(&*state(&app).await, EXPORTER).await;
    let (port, _unit) = listen(IP, 0).await;
    let first = listen_cadvisor(IP, 19104).await;
    enrolled_exporter(&app, json!({"port": port})).await;
    assert_eq!(open_cadvisor_ports(&app).await, [19104]);
    let serves_at = async |cadvisor: u16| {
        let mut target = native_target(IP);
        target["targets"] = json!([format!("{IP}:{cadvisor}")]);
        assert_eq!(cadvisor_targets(&app).await, [target]);
        assert!(open_cadvisor_ports(&app).await.contains(&cadvisor));
        app.get(METRICS_STATUS)
            .await
            .assert_json_path("data.exporters.0.mode", "host")
            .assert_json_path("data.exporters.0.port", port)
            .assert_json_path("data.exporters.0.node_exporter", "running")
            .assert_json_path("data.exporters.0.cadvisor", "running");
    };
    let onto_its_port = json!({"port": 19104});

    // The agent said no, and has the one from before running. The record is as it was.
    UNHEARD_MOVE.fail(
        action::METRICS_CADVISOR_CONVERGE,
        "metrics.cadvisor_not_ready",
    );
    refused_exporter(&app, onto_its_port.clone()).await;
    serves_at(19104).await;
    assert_eq!(open_cadvisor_ports(&app).await, [19104]);

    // The order never got there, or gets there only after the Hub gave up on it.
    let converge = action::METRICS_CADVISOR_CONVERGE;
    enable_unheard(&app, onto_its_port.clone(), converge, async || ()).await;
    serves_at(19104).await;
    gone(first).await;
    let second = listen_cadvisor(IP, 19105).await;
    serves_at(19105).await;
    // A Hub that restarts knows no less.
    let hub = state(&app).await;
    orbit_hub_core::operations::resume(&hub, |_, _| None)
        .await
        .unwrap();
    serves_at(19105).await;

    // Back at 19104 before the next try, whose order does get there.
    gone(second).await;
    let first = listen_cadvisor(IP, 19104).await;
    serves_at(19104).await;
    let (_, second) = enable_unheard(&app, onto_its_port.clone(), converge, async || {
        gone(first).await;
        Some(listen_cadvisor(IP, 19105).await)
    })
    .await;
    serves_at(19105).await;

    // Asked again, both have an endpoint of their own, and only cAdvisor's is open for it.
    let (_, _moved) = listen(IP, 19104).await;
    enrolled_exporter(&app, onto_its_port).await;
    let mut target = native_target(IP);
    target["targets"] = json!([format!("{IP}:19105")]);
    assert_eq!(cadvisor_targets(&app).await, [target]);
    assert_eq!(open_cadvisor_ports(&app).await, [19105]);
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.port", 19104)
        .assert_json_path("data.exporters.0.node_exporter", "running")
        .assert_json_path("data.exporters.0.cadvisor", "running");
    drop(second);
}

static UNHEARD_REMOVAL: InstanceHost = InstanceHost::new(false);

fn unheard_removal() -> Application {
    instance_host(&UNHEARD_REMOVAL)
}

/// The one in Docker answers, and the native one goes. When the Hub never hears of that, Prometheus still reads the one that is left.
#[laravel::test(app = unheard_removal)]
async fn a_removed_native_cadvisor_that_nobody_heard_of_hides_no_other(app: Application) {
    const IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 40);
    let _grafana = Grafana::start(&app, false).await;
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, IP).await;
    let stack = app.post(METRICS).json(json!({"node": NODE})).await;
    settled(&app, &accepted(&stack), "metrics.enable").await;
    strict_node(&*state(&app).await, EXPORTER).await;
    let (port, _unit) = listen(IP, 0).await;
    let native = listen_cadvisor(IP, 19104).await;
    let _docker = listen_cadvisor(IP, 19102).await;
    enrolled_exporter(&app, json!({"port": port})).await;
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);

    UNHEARD_REMOVAL.docker.store(true, Ordering::Relaxed);
    let removal = action::METRICS_CADVISOR_REMOVE;
    // It did not get there: the native one goes on.
    enable_unheard(&app, json!({"port": port}), removal, async || ()).await;
    assert_eq!(cadvisor_targets(&app).await, [native_target(IP)]);
    enable_unheard(&app, json!({"port": port}), removal, async || {
        gone(native).await
    })
    .await;
    assert_eq!(cadvisor_targets(&app).await, [docker_target(IP)]);
    assert!(open_cadvisor_ports(&app).await.contains(&19102));
    app.get(METRICS_STATUS)
        .await
        .assert_json_path("data.exporters.0.cadvisor", "running");

    enrolled_exporter(&app, json!({"port": port})).await;
    assert_eq!(cadvisor_targets(&app).await, [docker_target(IP)]);
    assert_eq!(open_cadvisor_ports(&app).await, [19102]);
}

/// Metrics on `NODE` with a Prometheus that somebody stopped, and Docker exporters on `EXPORTER`, which can be switched to strict access.
async fn stopped_prometheus(app: &Application) -> Grafana {
    use orbit_hub_core::firewall::{exposures::refresh, fake};

    let grafana = Grafana::start(app, false).await;
    seed_metrics_node(app).await;
    seed_node(app, EXPORTER, EXPORTER_IP).await;
    let stack = tool(app, "metrics-enable", json!({"node": NODE})).await;
    settled(app, &stack["operation"], "metrics.enable").await;
    let state = state(app).await;
    let agent = state.bus.agent().unwrap();
    db::set_nats_key(EXPORTER, "synthetic-exporter")
        .await
        .unwrap();
    db::record_seal_key(EXPORTER, &agent.seal_key(EXPORTER))
        .await
        .unwrap();
    agent.keep_firewall(EXPORTER, fake::Node::default());
    fake::make_switchable(&state, EXPORTER).await;
    enrolled_exporter(app, json!({"mode": "docker"})).await;
    db::sql("UPDATE processes SET desired_state = 'stopped', runtime_status = 'exited' WHERE name LIKE 'metrics-prometheus%'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    refresh(&state).await;
    grafana
}

/// Where the orders of `kind` for the Processes whose name begins with `name` stand among all that ran.
fn process_orders(agent: &Agent, kind: &str, name: &str) -> Vec<usize> {
    let runs = agent.runs().into_iter().enumerate();
    let own = runs.filter(|(_, run)| {
        run.kind == kind
            && run.params["name"]
                .as_str()
                .is_some_and(|own| own.starts_with(name))
    });
    own.map(|(at, _)| at).collect()
}

fn switched_at(agent: &Agent) -> usize {
    let runs = agent.runs();
    let switch = runs
        .iter()
        .rposition(|run| run.params["switch"].is_string());
    switch.expect("a switch")
}

async fn enable_again(app: &Application) -> Value {
    tool(app, "metrics-enable", json!({"node": NODE})).await["operation"].clone()
}

const PROMETHEUS: &str = "metrics-prometheus";

/// The former Prometheus is on its way out when somebody asks for strict access to the node of an exporter, whose operator denies the
/// scraper. The replacement was first: the switch waits until it started, and has nothing to do with the Processes and the Route after it.
#[laravel::test(app = working_node)]
async fn a_switch_waits_until_the_replaced_prometheus_started(app: Application) {
    use orbit_hub_core::firewall::fake::ask_for_strict;

    let _grafana = stopped_prometheus(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let before = process_orders(agent, action::PROCESS_CREATE, PROMETHEUS).len();
    deny_scraper("19100").await;
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    agent.hold_kind(action::PROCESS_DESTROY);
    agent.hold_kind(action::PROCESS_CREATE);
    let enable = enable_again(&app).await;
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&state, EXPORTER).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!switch.began(), "the replacement has its turn");
    // The next one to hold is the start itself.
    for (node, receipt) in agent.drain_pending() {
        assert!(state.bus.deliver_receipt(&node, receipt));
    }
    agent.wait_for_held_receipt().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!switch.began(), "it has yet to start");
    agent.hold(false);
    state.bus.release_held();
    settled(&app, &enable, "metrics.enable").await;
    assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
    let created = process_orders(agent, action::PROCESS_CREATE, PROMETHEUS);
    assert_eq!(created.len(), before + 1);
    assert!(created.last().unwrap() < &switched_at(agent));
}

/// The switch is first and has yet to be confirmed. Nothing of the former Prometheus goes and no other one starts before that. Then an
/// operator's deny for the scraper refuses it, and without one it starts.
#[laravel::test(app = working_node)]
async fn a_replaced_prometheus_starts_only_where_the_switch_lets_it_in(app: Application) {
    use orbit_hub_core::firewall::{fake::ask_for_strict, fake::until_waiting, paths};

    let _grafana = stopped_prometheus(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    deny_scraper("19100").await;
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let touched = || {
        [action::PROCESS_DESTROY, action::PROCESS_CREATE]
            .map(|kind| process_orders(agent, kind, PROMETHEUS).len())
    };
    let before = touched();
    agent.hold_kind(action::FIREWALL_APPLY);
    let switch = ask_for_strict(&state, EXPORTER).await;
    agent.wait_for_held_receipt().await;
    let enable = enable_again(&app).await;
    until_waiting(1).await;
    assert_eq!(touched(), before, "nothing before the switch is over");
    agent.hold(false);
    state.bus.release_held();
    assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
    let failed = outcome(&app, &enable, "metrics.enable").await;
    assert_eq!(failed, OperationStatus::Failed);
    let id = enable["id"].as_str().unwrap().parse().unwrap();
    let operation = db::get_operation(id).await.unwrap().unwrap();
    assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
    assert_eq!(touched(), before);

    let rules = db::sql("DELETE FROM firewall_rules").unwrap();
    rules.statement().await.unwrap();
    settled(&app, &enable_again(&app).await, "metrics.enable").await;
    assert_eq!(touched(), before.map(|orders| orders + 1));
}

/// The first Prometheus on a node with enrolled exporters elsewhere, and its private Route after it. Somebody asks for the switch of an
/// exporter's node while Prometheus starts. That waits for the start alone: the Operation goes on to the Route without a turn there.
#[laravel::test(app = working_node)]
async fn a_switch_during_the_first_start_holds_up_no_later_route(app: Application) {
    use orbit_hub_core::firewall::fake::ask_for_strict;

    let _grafana = stopped_prometheus(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let disable = tool(&app, "metrics-disable", json!({})).await;
    settled(&app, &disable["operation"], "metrics.disable").await;
    agent.hold_kind(action::PROCESS_CREATE);
    let enable = enable_again(&app).await;
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&state, EXPORTER).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!switch.began());
    agent.hold(false);
    state.bus.release_held();
    settled(&app, &enable, "metrics.enable").await;
    assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
    let sites = orders(&app, action::ROUTE_CADDY_CONVERGE).await;
    assert!(sites > 0, "the Route is published");
}

/// An exporter's own container starts while somebody asks for strict access to its node. It is ordered already, so the switch comes after it,
/// and has its port.
#[laravel::test(app = working_node)]
async fn a_switch_waits_until_an_exporter_started(app: Application) {
    use orbit_hub_core::firewall::fake::ask_for_strict;

    let _grafana = stopped_prometheus(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    let disable = app.request(Method::DELETE, EXPORTERS).await;
    settled(&app, &accepted(&disable), "metrics.exporter_disable").await;
    agent.hold_kind(action::PROCESS_CREATE);
    let put = app.request(Method::PUT, EXPORTERS);
    let enroll = accepted(&put.json(json!({"mode": "docker"})).await);
    agent.wait_for_held_receipt().await;
    let switch = ask_for_strict(&state, EXPORTER).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!switch.began());
    agent.hold(false);
    state.bus.release_held();
    settled(&app, &enroll, "metrics.exporter_enable").await;
    assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
    let first = process_orders(agent, action::PROCESS_CREATE, "metrics-node-exporter");
    assert!(first.last().unwrap() < &switched_at(agent));
    orbit_hub_core::firewall::exposures::refresh(&state).await;
    let names = metrics_exposures(agent).into_iter().map(|(name, _)| name);
    let both = [
        "cadvisor-19102-tcp-wireguard",
        "node-exporter-19100-tcp-wireguard",
    ];
    assert_eq!(names.collect::<Vec<_>>(), both);
}

/// A node with Instances that enrolls beside `EXPORTER`.
const SECOND: &str = "second";
const SECOND_EXPORTERS: &str = "/api/v1/metrics/exporters/second";

/// What has the Hub give Prometheus the configuration of this release.
#[derive(Clone, Copy)]
enum Upgraded {
    ByEnable,
    /// The setup of an exporter on another node, whose cAdvisor needs it.
    ByExporter,
}

/// A Prometheus of an earlier release scrapes `EXPORTER`, which is about to get strict access. With `failed` its last update failed, and
/// the next one makes its container again. It is neither replaced nor made before the switch is over, nor when an operator denies it the
/// exporter then. Without that it is, and a switch that somebody asks for meanwhile waits until it runs.
async fn an_upgrade_of_prometheus_waits_for_a_switch(app: Application, by: Upgraded, failed: bool) {
    use orbit_hub_core::firewall::fake::{self, ask_for_strict, queue_strict, until_waiting};
    use orbit_hub_core::firewall::{exposures::refresh, paths, snapshot};
    use orbit_proto::firewall::exposure::Access;

    let _grafana = stopped_prometheus(&app).await;
    let state = state(&app).await;
    let agent = state.bus.agent().unwrap();
    seed_node(&app, SECOND, Ipv4Addr::new(10, 44, 0, 12)).await;
    let prometheus = metrics_process(NODE, "metrics-prometheus-").await.unwrap();
    let outdated = async || {
        db::processes::set_spec(prometheus.id, &earlier_prometheus(&prometheus), Utc::now())
            .await
            .unwrap();
        let status = if failed { "failed" } else { "active" };
        let runs = "UPDATE processes SET desired_state = 'running', runtime_status = 'running', status = ?2 WHERE id = ?1";
        let query = db::sql(runs).unwrap().bind(prometheus.id).bind(status);
        query.statement().await.unwrap();
        refresh(&state).await;
    };
    let ask = async || match by {
        Upgraded::ByEnable => (enable_again(&app).await, "metrics.enable"),
        Upgraded::ByExporter => {
            let put = app.request(Method::PUT, SECOND_EXPORTERS);
            let put = put.json(json!({"mode": "docker"})).await;
            (accepted(&put), "metrics.exporter_enable")
        }
    };
    let started = || {
        [action::PROCESS_UPDATE, action::PROCESS_CREATE]
            .map(|kind| process_orders(agent, kind, PROMETHEUS).len())
    };
    let once = |before: [usize; 2]| match failed {
        true => [before[0], before[1] + 1],
        false => [before[0] + 1, before[1]],
    };
    let back = async || {
        let back = fake::switch(&state, EXPORTER, Access::Legacy).await;
        let back = back.unwrap().expect("it was strict");
        let wait = Duration::from_secs(5);
        let done = orbit_hub_core::operations::wait_settled(&state, back.id, wait).await;
        assert_eq!(done.unwrap().status, db::Status::Succeeded);
    };

    outdated().await;
    let rule = deny_scraper("19100").await;
    refresh(&state).await;
    for denies in [true, false] {
        if !denies {
            back().await;
            db::firewall::delete(rule).await.unwrap();
            snapshot::deliver(&state, EXPORTER).await.unwrap();
        }
        let before = started();
        let switch = queue_strict(&state, EXPORTER).await;
        let (asked, kind) = ask().await;
        until_waiting(1).await;
        assert_eq!(started(), before, "nothing before the switch is over");
        assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
        if denies {
            let status = outcome(&app, &asked, kind).await;
            assert_eq!(status, OperationStatus::Failed);
            let id = asked["id"].as_str().unwrap().parse().unwrap();
            let operation = db::get_operation(id).await.unwrap().unwrap();
            assert_eq!(operation.error_code.as_deref(), Some(paths::NOT_OPEN));
            assert_eq!(started(), before);
        } else {
            settled(&app, &asked, kind).await;
            assert_eq!(started(), once(before));
        }
    }

    // The other way round.
    back().await;
    outdated().await;
    let before = started();
    agent.hold_kind(match failed {
        true => action::PROCESS_CREATE,
        false => action::PROCESS_UPDATE,
    });
    let (asked, kind) = ask().await;
    agent.wait_for_held_receipt().await;
    assert_eq!(started(), once(before));
    let switch = ask_for_strict(&state, EXPORTER).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!switch.began(), "it has yet to start");
    agent.hold(false);
    state.bus.release_held();
    settled(&app, &asked, kind).await;
    assert_eq!(switch.ends(&state).await.status, db::Status::Succeeded);
}

#[laravel::test(app = working_node)]
async fn an_older_prometheus_is_replaced_after_the_switch_of_an_exporter(app: Application) {
    an_upgrade_of_prometheus_waits_for_a_switch(app, Upgraded::ByEnable, false).await;
}

#[laravel::test(app = working_node)]
async fn a_failed_prometheus_is_made_again_after_the_switch_of_an_exporter(app: Application) {
    an_upgrade_of_prometheus_waits_for_a_switch(app, Upgraded::ByEnable, true).await;
}

#[laravel::test(app = working_node)]
async fn an_exporter_replaces_an_older_prometheus_after_the_switch_of_another(app: Application) {
    an_upgrade_of_prometheus_waits_for_a_switch(app, Upgraded::ByExporter, false).await;
}

#[laravel::test(app = working_node)]
async fn an_exporter_makes_a_failed_prometheus_again_after_the_switch_of_another(app: Application) {
    an_upgrade_of_prometheus_waits_for_a_switch(app, Upgraded::ByExporter, true).await;
}

/// The `node_exporter` that Orbit runs in Docker shows what the agent of its node measures. One from before that is brought up to date when
/// its node converges or somebody asks for it again, and one that is up to date is left alone.
#[laravel::test(app = testing_docker_exporter_update)]
async fn a_docker_exporter_reads_what_the_agent_measures(app: Application) {
    seed_metrics_node(&app).await;
    seed_node(&app, EXPORTER, EXPORTER_IP).await;
    let put = || {
        app.request(Method::PUT, EXPORTERS)
            .json(json!({"mode": "docker"}))
    };
    settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
    let owner = db::processes::Owner::Node(EXPORTER.into());
    let all = db::processes::list_processes(&owner, None, 10)
        .await
        .unwrap();
    let exporter = all
        .into_iter()
        .find(|p| p.name.starts_with("metrics-node-exporter-"));
    let exporter = exporter.unwrap();
    let folder = "--collector.textfile.directory=/rootfs/var/lib/prometheus/node-exporter";
    let command = exporter.spec["startup"]["command"].as_array().unwrap();
    assert!(command.iter().any(|argument| argument == folder));
    let mut former = exporter.spec.clone();
    let command = former["startup"]["command"].as_array_mut().unwrap();
    command.retain(|argument| argument != folder);
    let agent = state(&app).await.bus.agent().unwrap().clone();
    let updates = || {
        let runs = agent.runs().into_iter();
        runs.filter(|run| run.kind == action::PROCESS_UPDATE)
            .count()
    };
    for (at, converges) in [true, false].into_iter().enumerate() {
        db::processes::set_spec(exporter.id, &former, Utc::now())
            .await
            .unwrap();
        for _ in 0..2 {
            if converges {
                orbit_hub_core::extensions::node_converged(EXPORTER).await;
            } else {
                settled(&app, &accepted(&put().await), "metrics.exporter_enable").await;
            }
            let now = db::processes::get_process(exporter.id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(now.spec, exporter.spec, "converges: {converges}");
            assert_eq!(updates(), at + 1, "converges: {converges}");
        }
    }
}

fn testing_docker_exporter_update() -> Application {
    crate::app::testing_mcp_with(|state| {
        let agent = Agent::new(move |kind, _| match kind {
            action::PROCESS_CREATE => Ok(json!({"state": "running"})),
            action::PROCESS_UPDATE => Ok(json!({"outcome": "applied", "state": "running"})),
            rpc::kind::DOCKER_PROCESS_STATE => Ok(json!("running")),
            rpc::kind::DOCKER_AVAILABLE => Ok(json!(true)),
            _ => Ok(json!({})),
        });
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}
