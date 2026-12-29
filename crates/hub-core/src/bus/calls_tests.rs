//! Calls to nodes on both transports: a real message bus with agents on it, beside the fake agent on NATS.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use chrono::Utc;
use laravel::Application;
use orbit_bus_client::Client;
use orbit_bus_client::client::Serving;
use orbit_bus_proto::{Refusal, fleet};
use orbit_proto::rpc::{self, Call as _};
use serde_json::{Value, json};

use super::{Bus, Callee, fake::Agent};
use crate::live_bus::{LiveBus, eventually, identity};
use crate::presence::{self, ConnId, Transport};
use crate::{AppState, db, operations};

const LIMIT: Duration = Duration::from_secs(20);
const SECRET: &str = "synthetic-hunter2";

fn app() -> Application {
    crate::testing::testing_with(|state| {
        let agent = Agent::new(|_, _| Ok(json!({"unit": "u", "output": "over NATS"})));
        state.bus = Arc::new(Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent));
    })
}

async fn record(name: &str, address: &str) {
    db::insert_node(name, name, &[], Utc::now()).await.unwrap();
    db::access::set_address(name, Some(address)).await.unwrap();
}

/// A node whose agent is connected over NATS.
async fn on_nats(state: &AppState, name: &str, address: &str) {
    record(name, address).await;
    db::set_nats_key(name, name).await.unwrap();
    let key = state.bus.agent().unwrap().seal_key(name);
    db::record_seal_key(name, &key).await.unwrap();
    presence::test_connect(state, name, ConnId::new("test", 1), Utc::now()).await;
}

/// The nodes that got a call over NATS.
fn over_nats(state: &AppState) -> Vec<String> {
    let runs = state.bus.agent().unwrap().runs();
    runs.into_iter().map(|run| run.node).collect()
}

/// A call whose name says what the agent on the bus does with it.
fn logs(name: &str) -> rpc::ProcessLogs {
    rpc::ProcessLogs {
        process_id: 1,
        name: name.into(),
        instance_id: None,
        production: false,
        runtime: rpc::ProcessRuntime::Systemd,
        lines: 10,
    }
}

type Asked = Arc<Mutex<Vec<Value>>>;

/// Answers the calls to `node` over `agent`, and notes each.
async fn serve(agent: &Client, node: &str) -> (Serving, Asked) {
    let asked = Asked::default();
    let calls = Arc::clone(&asked);
    let subject = fleet::to_node(&identity(node).await, fleet::RPC);
    let serving = agent.serve_calls(&subject, move |request| {
        let call: Value = serde_json::from_slice(&request.payload).unwrap();
        calls.lock().unwrap().push(call.clone());
        async move {
            let answer = match call["params"]["name"].as_str() {
                Some("missing") => rpc::Answer::Error("process.not_found: gone".into()),
                Some("refused") => return Err(Refusal::new("synthetic.hunter", SECRET)),
                Some("garbled") => return Ok(Bytes::from(format!("{{{SECRET}"))),
                Some("hangs") => std::future::pending().await,
                _ => rpc::Answer::Ok(json!({"unit": "u", "output": "over the bus"})),
            };
            Ok(serde_json::to_vec(&answer).unwrap().into())
        }
    });
    (serving.await.unwrap(), asked)
}

/// A call follows its node: to the bus while the node is there, whatever NATS has, and to NATS otherwise. A node that was never
/// on NATS needs no seal key.
#[laravel::test(app = app)]
async fn a_call_takes_the_transport_that_reaches_its_node(app: Application) {
    let state: AppState = (*crate::testing::state(&app).await).clone();
    let bus = LiveBus::serving(&state).await;
    on_nats(&state, "old", "10.44.0.31").await;
    on_nats(&state, "both", "10.44.0.32").await;
    record("new", "10.44.0.33").await;
    let ask = async |node: &str, name: &str| {
        let call = logs(name);
        let answer = tokio::time::timeout(LIMIT, operations::call(&state, node, &call));
        answer.await.unwrap().map(|reply| reply.output)
    };
    assert_eq!(ask("both", "worker").await.unwrap(), "over NATS");
    assert!(
        ask("new", "worker")
            .await
            .unwrap_err()
            .contains("no seal key")
    );
    assert_eq!(
        ask("nobody", "worker").await.unwrap_err(),
        "node nobody not found"
    );

    let both = bus.join(&state, "both").await;
    let new = bus.join(&state, "new").await;
    let (_both, asked) = serve(&both, "both").await;
    let (_new, _) = serve(&new, "new").await;
    assert_eq!(ask("both", "worker").await.unwrap(), "over the bus");
    assert_eq!(ask("new", "worker").await.unwrap(), "over the bus");
    assert_eq!(ask("old", "worker").await.unwrap(), "over NATS");
    assert_eq!(over_nats(&state), ["both", "old"]);
    let sent = asked.lock().unwrap()[0].clone();
    let expected = serde_json::to_value(logs("worker")).unwrap();
    assert_eq!(
        sent,
        json!({"kind": rpc::ProcessLogs::KIND, "params": expected})
    );

    // The agent's own error reaches the caller as it always did. Of anything else only a code does.
    assert_eq!(
        ask("both", "missing").await.unwrap_err(),
        "process.not_found: gone"
    );
    for (name, why) in [("refused", "bus.refused"), ("garbled", "malformed")] {
        let error = ask("both", name).await.unwrap_err();
        assert!(error.contains(why) && !error.contains("hunter"), "{error}");
    }
    let callee = Callee::find(&state, "both").await.unwrap().unwrap();
    let limit = Duration::from_millis(300);
    let late = callee.answer(&state, &logs("hangs"), limit, LIMIT).await;
    assert_eq!(late, Err(rpc::CallError::TimedOut));
    assert_eq!(over_nats(&state), ["both", "old"], "nothing turned to NATS");

    both.close().await;
    new.close().await;
    let nats = Some(Transport::Nats);
    eventually(async || state.presence.transport("both") == nats).await;
    assert_eq!(ask("both", "worker").await.unwrap(), "over NATS");
    eventually(async || state.presence.transport("new").is_none()).await;
    assert!(ask("new", "worker").await.is_err());
}

/// An agent that restarts is away for a moment. Nobody got the call then, so it is sent again, and meets the agent on the bus,
/// also when that is where it comes back only now.
#[laravel::test(app = app)]
async fn a_call_waits_for_an_agent_that_comes_back_on_the_bus(app: Application) {
    let state: AppState = (*crate::testing::state(&app).await).clone();
    let bus = LiveBus::serving(&state).await;
    record("new", "10.44.0.33").await;
    let agent = bus.join(&state, "new").await;
    let callee = Callee::find(&state, "new").await.unwrap().unwrap();
    let call = logs("worker");
    let nobody = callee.answer(&state, &call, LIMIT, Duration::ZERO);
    assert_eq!(nobody.await, Err(rpc::CallError::NoResponders));

    agent.close().await;
    eventually(async || state.presence.transport("new").is_none()).await;
    let restarted = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let agent = bus.join(&state, "new").await;
        let serving = serve(&agent, "new").await;
        (agent, serving)
    };
    let call = callee.call(&state, &call, LIMIT, LIMIT);
    let (reply, (_agent, (_serving, asked))) = tokio::join!(call, restarted);
    assert_eq!(reply.unwrap().output, "over the bus");
    assert_eq!(asked.lock().unwrap().len(), 1);
}

/// The Hub loses the bus while a node is at a call. Nobody knows what became of it, so it fails soon, and goes nowhere else.
#[laravel::test(app = app)]
async fn a_call_lost_with_the_bus_fails_and_never_turns_to_nats(app: Application) {
    let state: AppState = (*crate::testing::state(&app).await).clone();
    let mut bus = LiveBus::serving(&state).await;
    on_nats(&state, "both", "10.44.0.32").await;
    let agent = bus.join(&state, "both").await;
    let (_serving, asked) = serve(&agent, "both").await;
    let callee = Callee::find(&state, "both").await.unwrap().unwrap();
    let call = logs("hangs");
    let lost = async {
        eventually(async || !asked.lock().unwrap().is_empty()).await;
        bus.stop().await;
    };
    let began = Instant::now();
    let call = callee.answer(&state, &call, Duration::from_secs(60), LIMIT);
    let (answer, ()) = tokio::join!(call, lost);
    assert!(
        matches!(answer, Err(rpc::CallError::Failed(_))),
        "{answer:?}"
    );
    assert!(began.elapsed() < LIMIT, "it waited for the call's limit");
    assert!(over_nats(&state).is_empty());
    // The next one takes what reaches the node then.
    eventually(async || state.presence.transport("both") == Some(Transport::Nats)).await;
    let next = logs("worker");
    let next = callee.call(&state, &next, LIMIT, Duration::ZERO);
    assert_eq!(next.await.unwrap().output, "over NATS");
}

/// Neither a call, nor its answer, nor a line of a live log gets into the Hub's log, whatever goes wrong with it. The log is the
/// whole process's, so the test runs again as the only one of a process of its own.
#[laravel::test(app = app)]
async fn no_log_shows_what_a_call_or_a_live_log_holds(app: Application) {
    use futures::StreamExt as _;

    const CHILD: &str = "ORBIT_TEST_CALL_LOG_CHILD";
    const TEST: &str = "bus::calls_tests::no_log_shows_what_a_call_or_a_live_log_holds";
    if std::env::var_os(CHILD).is_none() {
        let status = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .status();
        assert!(
            status.await.unwrap().success(),
            "it failed in its own process"
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
        .with_ansi(false)
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let state: AppState = (*crate::testing::state(&app).await).clone();
    let bus = LiveBus::serving(&state).await;
    record("new", "10.44.0.33").await;
    let agent = bus.join(&state, "new").await;
    let (_serving, asked) = serve(&agent, "new").await;
    let _logs = agent
        .serve_logs(
            &fleet::to_node(&identity("new").await, fleet::LOG),
            async |_, log| {
                let line = json!({"event": "log.lines", "data": {"lines": [SECRET]}});
                for frame in [String::new(), format!("{{{SECRET}"), line.to_string()] {
                    log.send(frame.into()).await.ok();
                }
                Err(Refusal::new("synthetic.hunter", SECRET))
            },
        )
        .await
        .unwrap();
    let query = rpc::DatabaseQuery {
        login: rpc::DatabaseLogin {
            driver: rpc::SqlDriver::Pgsql,
            address: "10.44.0.9".into(),
            port: 5432,
            database: "shop".into(),
            username: "shop".into(),
            password: SECRET.into(),
        },
        sql: format!("select '{SECRET}'"),
    };
    // The answer is none to a query, and the error says nothing of either.
    let error = operations::call(&state, "new", &query).await.unwrap_err();
    assert!(!error.contains("hunter"), "{error}");
    assert_eq!(
        asked.lock().unwrap()[0]["params"]["login"]["password"],
        SECRET
    );
    for name in ["refused", "garbled"] {
        let error = operations::call(&state, "new", &logs(name)).await;
        assert!(!error.unwrap_err().contains("hunter"));
    }
    let values = vec![SECRET.to_owned()];
    let log = crate::logs::follow(&state, "new", json!({}), 5, values, "logs_failed");
    let mut log = log.await.unwrap().into_body().into_data_stream();
    let mut lines = String::new();
    while let Some(line) = log.next().await {
        lines.push_str(std::str::from_utf8(&line.unwrap()).unwrap());
    }
    assert!(
        lines.contains("[REDACTED]") && lines.contains("log.ended"),
        "{lines}"
    );
    assert!(!lines.contains("hunter"), "{lines}");

    let log = std::fs::read_to_string(&path).unwrap();
    assert!(log.contains("a live log broke off"), "{log}");
    assert!(!log.contains("hunter"), "{log}");
}
