//! `nats` relocation against the fake agent and a fake Hub host: a managed source and the local agentless Hub source,
//! each across the Hub's controlled restart; a remote agentless refusal; a failure before the cutover rolling back;
//! a retirement failure continued by a new request; and a fenced source that nothing ever starts again.

use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use axum::http::{Method, StatusCode};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_broker_handoff::{self as h, SourceRestart, marker};
use orbit_hub_core::firewall::{exposures::refresh, fake, paths};
use orbit_proto::hub_switch::{BrokerHandoffStage, BrokerHandoffStep};
use orbit_proto::{ActionError, LEGACY_HUB_ROLE, action};
use serde_json::{Value, json};

use super::{Host, Local, set_test_host};
use crate::api::tests::{TestState, call, finished, state};
use crate::bus::fake::Agent;
use crate::db::{self, broker as bdb};

const CERT: &str = "4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a";
/// The destination's WireGuard address and the broker URL it serves on the default client port.
const DESTINATION: &str = "10.6.0.11";
const URL: &str = "nats://10.6.0.11:4222";
const SERVING: &str = crate::api::tests::SERVING_NODE;

const OK: u8 = 0;
/// The source's first `broker.retire` fails.
const RETIRE_FAILS: u8 = 1;
/// The destination's `hub_switch.confirm` fails: its switch rolled back.
const CONFIRM_FAILS: u8 = 2;
/// The second agent's `hub_switch.execute` fails, before the cutover.
const EXECUTE_FAILS: u8 = 3;
/// The source refuses its fence, after the cutover: its broker still runs.
const FENCE_REFUSED: u8 = 4;

fn agent(mode: u8) -> Arc<Agent> {
    let retire_failed = AtomicBool::new(false);
    Agent::new_with_node(move |node, kind, params| {
        Ok(match kind {
            action::BROKER_HANDOFF_STAGE if params["side"].get("source").is_some() => {
                json!({"certificate_sha256": CERT, "replay": false})
            }
            action::BROKER_SOURCE_FENCE if mode == FENCE_REFUSED => {
                return Err(ActionError::coded("broker.fence_failed", "it still runs"));
            }
            action::BROKER_SOURCE_FENCE => {
                json!({"stopped": 4242, "replay": false, "manifest": {}, "switched": true})
            }
            action::BROKER_RETIRE
                if mode == RETIRE_FAILS && !retire_failed.swap(true, Ordering::Relaxed) =>
            {
                return Err(ActionError::coded(
                    "broker.retire_failed",
                    "nats-server.service is not masked and stopped",
                ));
            }
            action::BROKER_RETIRE => json!({"retired": true, "masked": true}),
            action::HUB_SWITCH_CONFIRM if mode == CONFIRM_FAILS && node == "dst" => {
                return Err(ActionError::coded(
                    "hub_switch.rolled_back",
                    "the switch rolled back at its deadline",
                ));
            }
            action::HUB_SWITCH_EXECUTE if mode == EXECUTE_FAILS && node == "hub" => {
                return Err(ActionError::coded("hub_switch.failed", "apply failed"));
            }
            _ => json!({}),
        })
    })
}

/// The local Hub's broker unit, as systemd would run it.
#[derive(Default)]
struct FakeService {
    unit_file: PathBuf,
    running: Mutex<bool>,
    calls: Mutex<Vec<&'static str>>,
}

impl FakeService {
    fn call(&self, what: &'static str) {
        self.calls.lock().unwrap().push(what);
    }

    fn calls(&self) -> Vec<&'static str> {
        self.calls.lock().unwrap().clone()
    }
}

impl h::Service for FakeService {
    fn unit_pid(&self) -> Result<Option<u32>, String> {
        Ok((*self.running.lock().unwrap()).then_some(4242))
    }
    fn unit_mask(&self) -> Result<(), String> {
        self.call("mask");
        let _ = std::fs::remove_file(&self.unit_file);
        std::os::unix::fs::symlink("/dev/null", &self.unit_file).map_err(|e| e.to_string())
    }
    fn unit_unmask(&self) -> Result<(), String> {
        self.call("unmask");
        std::fs::remove_file(&self.unit_file).map_err(|e| e.to_string())
    }
    fn unit_stop(&self) -> Result<(), String> {
        self.call("stop");
        *self.running.lock().unwrap() = false;
        Ok(())
    }
    fn unit_reload(&self) -> Result<(), String> {
        self.call("reload");
        Ok(())
    }
    fn unit_start(&self) -> Result<(), String> {
        self.call("start");
        *self.running.lock().unwrap() = true;
        Ok(())
    }
    fn wait_exit(&self, _: u32, _: std::time::Duration) -> Result<(), String> {
        Ok(())
    }
    fn own_store(&self, _: &Path) -> Result<(), String> {
        Ok(())
    }
}

/// The Hub's host: the local source on the real handoff primitives in a scratch folder, and a restart that, like the
/// real one, never answers: the test stops this Hub and starts the next on the same database.
struct FakeHost {
    local: Option<Local<FakeService>>,
    restarts: AtomicUsize,
    /// How often the job waited for a managed destination to accept connections.
    waits: AtomicUsize,
}

impl FakeHost {
    fn managed() -> Arc<Self> {
        Arc::new(Self {
            local: None,
            restarts: AtomicUsize::new(0),
            waits: AtomicUsize::new(0),
        })
    }

    /// A running local broker with a populated store under `dir`.
    fn local(dir: &Path) -> Arc<Self> {
        let unit_file = dir.join("nats-server.service");
        std::fs::write(&unit_file, "[Service]\nExecStart=/bin/nats-server\n").unwrap();
        let paths = h::Paths {
            etc: dir.join("etc").display().to_string(),
            config: dir.join("etc/nats.conf").display().to_string(),
            pem: dir.join("etc/ws.pem").display().to_string(),
            unit_file: unit_file.display().to_string(),
            store: dir.join("store").display().to_string(),
        };
        h::transfer::test_support::populate(&dir.join("store"));
        Arc::new(Self {
            local: Some(Local {
                paths,
                handoff: h::Handoff::new(dir.join("handoff")),
                service: FakeService {
                    unit_file,
                    running: Mutex::new(true),
                    calls: Mutex::default(),
                },
            }),
            restarts: AtomicUsize::new(0),
            waits: AtomicUsize::new(0),
        })
    }

    fn source(&self) -> &Local<FakeService> {
        self.local
            .as_ref()
            .expect("a managed source runs nothing on the Hub's host")
    }
}

impl Host for FakeHost {
    fn stage(&self, stage: &BrokerHandoffStage) -> Result<String, String> {
        self.source().stage(stage)
    }

    fn fence(&self, step: &BrokerHandoffStep) -> Result<Value, String> {
        self.source().fence(step)
    }

    /// The destination pulled the archive and reports that it accepts writes.
    fn serve(&self) -> BoxFuture<'static, Result<(), String>> {
        let handoff = self.source().handoff.clone();
        let operation = handoff.stage().unwrap().unwrap().operation_id;
        Box::pin(async move { handoff.mark(marker::ACCEPTED, operation) })
    }

    fn retire(&self, step: &BrokerHandoffStep) -> Result<bool, String> {
        self.source().retire(step)
    }

    /// The destination imported the store and accepts the Hub's connection.
    fn destination_accepts(
        &self,
        url: String,
        _seed: String,
        _until: chrono::DateTime<Utc>,
    ) -> BoxFuture<'static, Result<(), String>> {
        assert_eq!(url, URL);
        self.waits.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn restart_hub(&self) -> BoxFuture<'static, String> {
        self.restarts.fetch_add(1, Ordering::SeqCst);
        Box::pin(futures::future::pending())
    }
}

/// `src` holds the broker unless the local Hub does; `hub` is a managed node with the Hub's role.
async fn fleet(agent: &Agent, local: bool) {
    let now = Utc::now();
    for (name, host, wg) in [
        ("src", "10.0.0.10", "10.6.0.10"),
        ("dst", "10.0.0.11", DESTINATION),
        ("hub", "10.0.0.12", "10.6.0.12"),
    ] {
        db::insert_node_with_settings(
            name,
            host,
            &[],
            &orbit_proto::RoleSettings::default(),
            Some(wg),
            now,
        )
        .await
        .unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_heartbeat(name, now).await.unwrap();
    }
    db::set_role("hub", "hub", "active", now).await.unwrap();
    let holder = if local { SERVING } else { "src" };
    db::set_role(holder, "nats", "active", now).await.unwrap();
}

async fn relocate(s: &TestState, from: &str) -> (StatusCode, Value) {
    call(
        s,
        Method::POST,
        "/api/v1/nodes/dst/roles/nats/relocate",
        Some(json!({"force": true, "from": from})),
    )
    .await
}

async fn nats_holders() -> Vec<(String, String)> {
    db::node_settings::role_holders("nats").await.unwrap()
}

fn kinds(agent: &Agent, node: &str) -> Vec<String> {
    agent
        .runs()
        .iter()
        .filter(|r| r.node == node)
        .map(|r| r.kind.clone())
        .collect()
}

fn count(agent: &Agent, kind: &str) -> usize {
    agent.runs().iter().filter(|r| r.kind == kind).count()
}

/// The Hub restarted on the stored broker row: it dials the destination.
fn on_destination(state: &mut crate::AppState) {
    let stored = bdb::BrokerSettings::new(bdb::BrokerOwner::External, URL, URL).unwrap();
    state.broker = Arc::new(orbit_hub_core::EffectiveBroker::from_stored(&stored));
}

/// One relocation across the controlled restart: the first Hub admits it and runs until it asks for its restart,
/// then stops; the second, dialing the stored broker, resumes it. Answers the Operation's id and its settled record.
struct Restart {
    dir: PathBuf,
    path: PathBuf,
    key: String,
    agent: Arc<Agent>,
    host: Arc<FakeHost>,
    /// The nodes with strict access.
    strict: &'static [&'static str],
}

/// The agents of `nodes` say that they can render strict access, as their first reports do, and the Hub gives them that.
async fn announce(s: &TestState, nodes: &[&str]) {
    for node in nodes {
        fake::announce_strict(s, node).await;
    }
}

/// The names of the exposures in the snapshot that `node` holds.
fn exposed(agent: &Agent, node: &str) -> Vec<String> {
    let held = agent.firewall(node, |f| f.held.clone());
    let exposures = held.map(|held| held.exposures).unwrap_or_default();
    exposures.into_iter().map(|e| e.name).collect()
}

impl Restart {
    fn new(agent: Arc<Agent>, host: impl FnOnce(&Path) -> Arc<FakeHost>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("orbit-relocate-nats-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = host(&dir);
        Self {
            path: dir.join("hub.db"),
            dir,
            key: Encrypter::generate_key(Cipher::Aes256Cbc),
            agent,
            host,
            strict: &[],
        }
    }

    /// The first Hub: admits the relocation and runs it to its restart request.
    fn first(&self, local: bool) -> String {
        self.first_beside(local, async |_| (), async |_| ())
    }

    /// [`Self::first`], with what happens right before the request and right after it.
    fn first_beside(
        &self,
        local: bool,
        before: impl AsyncFnOnce(&TestState),
        beside: impl AsyncFnOnce(&TestState),
    ) -> String {
        let app = crate::app::testing_on(&self.path, &self.key, Arc::clone(&self.agent));
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            let s = state(&app).await;
            set_test_host(&s, self.host.clone());
            fleet(&self.agent, local).await;
            for node in self.strict {
                self.agent.keep_firewall(node, fake::Node::default());
            }
            announce(&s, self.strict).await;
            before(&s).await;
            let (status, reply) = relocate(&s, if local { SERVING } else { "src" }).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
            assert_eq!(reply["data"]["kind"], "node.role_relocate", "{reply}");
            beside(&s).await;
            for _ in 0..500 {
                if self.host.restarts.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(
                self.host.restarts.load(Ordering::SeqCst),
                1,
                "the Hub never asked to restart"
            );
            // Stored only after the fence and the destination's acceptance, before the restart: the next start dials
            // the destination, and no handoff is pending any more.
            let stored = bdb::get().await.unwrap().expect("the new broker row");
            assert_eq!(
                (stored.owner(), stored.hub_url(), stored.agent_url()),
                (bdb::BrokerOwner::External, URL, URL)
            );
            assert!(bdb::handoff().await.unwrap().is_none());
            assert_eq!(
                nats_holders().await,
                [("dst".to_owned(), "active".to_owned())]
            );
            reply["data"]["id"].as_str().unwrap().to_owned()
        }))
    }

    /// A Hub started again on the same database after the restart, dialing the destination; `work` runs in it.
    fn again<T>(&self, work: impl AsyncFnOnce(&TestState) -> T) -> T {
        self.again_with(on_destination, work)
    }

    /// A Hub started again on the same database, dialing the broker `broker` sets; `work` runs in it.
    fn again_with<T>(
        &self,
        broker: fn(&mut crate::AppState),
        work: impl AsyncFnOnce(&TestState) -> T,
    ) -> T {
        let app = crate::app::testing_on_changed(
            &self.path,
            &self.key,
            Arc::clone(&self.agent),
            Arc::new(crate::bootstrap::testing::FakeBootstrap::default()),
            broker,
        );
        laravel::testing::__run(app.scope(async || {
            let s = state(&app).await;
            set_test_host(&s, self.host.clone());
            for node in ["src", "dst", "hub"] {
                crate::presence::test_seen(node, "0.1.0", Utc::now())
                    .await
                    .unwrap();
            }
            announce(&s, self.strict).await;
            crate::operations::resume(&s).await.unwrap();
            work(&s).await
        }))
    }
}

impl Drop for Restart {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The handoff's key reaches the two sides in sealed orders only, never an Operation's record or step.
async fn assert_key_never_recorded(agent: &Agent) {
    let key = agent
        .runs()
        .iter()
        .find(|r| r.kind == action::BROKER_HANDOFF_STAGE)
        .and_then(|r| r.params["key"].as_str().map(str::to_owned))
        .expect("a staged handoff key");
    crate::api::tests::assert_operations_hold_none_of(&[&key]).await;
    let steps: Vec<String> = db::sql("SELECT result FROM operation_steps")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get::<String>(0).unwrap())
        .collect();
    assert!(
        steps.iter().all(|s| !s.contains(&key)),
        "a step holds the key"
    );
}

/// The Hub is stopped between the cutover (the broker row and the role moved, the source fenced) and the fleet's
/// confirmation; the Hub that starts again dials the destination and finishes: every agent confirmed, the managed
/// Hub node's firewall converged, the source retired. Nothing ran twice, and nothing rolled back.
#[test]
fn nats_relocate_resumes_cleanly_after_the_hub_restart_from_a_managed_source() {
    let run = Restart::new(agent(OK), |_| FakeHost::managed());
    let id = run.first(false);
    // Before the restart: the destination installed passively, both sides staged, every agent prepared, every agent
    // but the source switched, and the source fenced. No confirmation yet.
    assert_eq!(
        kinds(&run.agent, "src"),
        [
            action::BROKER_HANDOFF_STAGE,
            action::HUB_SWITCH_PREPARE,
            action::BROKER_SOURCE_FENCE
        ]
    );
    assert_eq!(
        kinds(&run.agent, "dst"),
        [
            action::BROKER_PASSIVE_INSTALL,
            action::BROKER_HANDOFF_STAGE,
            action::HUB_SWITCH_PREPARE,
            action::HUB_SWITCH_EXECUTE
        ]
    );
    assert_eq!(count(&run.agent, action::HUB_SWITCH_CONFIRM), 0);

    run.again(async |s| {
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["input"]["local_source"], false, "{done}");
        assert_eq!(done["input"]["broker_url"], URL, "{done}");
        for node in ["src", "dst", "hub"] {
            assert_eq!(
                kinds(&run.agent, node)
                    .iter()
                    .filter(|k| *k == action::HUB_SWITCH_CONFIRM)
                    .count(),
                1,
                "{node}"
            );
        }
        let converge: Vec<_> = run
            .agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::NODE_CONVERGE)
            .collect();
        assert_eq!(converge.len(), 1);
        assert_eq!(converge[0].node, "hub");
        assert_eq!(converge[0].params["roles"], json!(["hub"]));
        assert!(converge[0].params["transport_ports"].is_object());
        assert_eq!(
            kinds(&run.agent, "src").last().unwrap(),
            action::BROKER_RETIRE
        );
        assert_eq!(count(&run.agent, action::BROKER_SOURCE_FENCE), 1);
        assert_eq!(count(&run.agent, action::BROKER_PASSIVE_INSTALL), 1);
        for never in [
            action::HUB_SWITCH_ROLLBACK,
            action::ROLE_REMOVE,
            action::ROLE_ADD,
        ] {
            assert_eq!(count(&run.agent, never), 0, "{never}");
        }
        let mut orders: Vec<_> = run.agent.runs().iter().map(|r| r.order.clone()).collect();
        let all = orders.len();
        orders.sort();
        orders.dedup();
        assert_eq!(orders.len(), all, "an order ran twice");
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );
        assert_eq!(run.host.restarts.load(Ordering::SeqCst), 1);
        assert_key_never_recorded(&run.agent).await;
    });
}

const BROKER: &str = "broker-4222-tcp-wireguard";
const HANDOFF: &str = "broker-handoff-4290-tcp-wireguard";

/// Between a source and a destination with strict access, the store's port is open to the destination alone and only while
/// the store moves, and the destination admits the fleet before it takes over.
#[test]
fn nats_relocate_opens_the_handoff_and_the_new_broker_before_it_uses_them() {
    let mut run = Restart::new(agent(OK), |_| FakeHost::managed());
    run.strict = &["src", "dst"];
    let id = run.first(false);
    let runs = run.agent.runs();
    let at = |node: &str, kind: &str| {
        let found = runs.iter().position(|r| r.node == node && r.kind == kind);
        found.unwrap_or_else(|| panic!("{node}: {kind}"))
    };
    // Where `node` first got a snapshot with this exposure, and who may use it.
    let opens = |node: &str, name: &str| {
        let sent = runs.iter().enumerate().filter(|(_, r)| r.node == node);
        let mut sent = sent.filter(|(_, r)| r.kind == action::FIREWALL_APPLY);
        let (at, run) = sent
            .find(|(_, r)| r.params["snapshot"]["exposures"].to_string().contains(name))
            .unwrap_or_else(|| panic!("{node}: {name}"));
        (at, run.params["snapshot"]["source_sets"][name].clone())
    };
    let (opened, consumers) = opens("src", HANDOFF);
    assert_eq!(consumers, json!([DESTINATION]));
    assert!(opened < at("src", action::BROKER_HANDOFF_STAGE));
    let (opened, consumers) = opens("dst", BROKER);
    assert_eq!(
        consumers,
        Value::Null,
        "everyone on WireGuard dials the broker"
    );
    assert!(opened < at("dst", action::BROKER_PASSIVE_INSTALL));
    assert!(!exposed(&run.agent, "dst").contains(&HANDOFF.to_owned()));

    // The next Hub gets as far as the source's retirement: every agent confirmed the new broker.
    run.agent.hold_kind(action::BROKER_RETIRE);
    run.again(async |s| {
        refresh(s).await;
        assert!(exposed(&run.agent, "src").contains(&BROKER.to_owned()));
        run.agent.wait_for_held_receipt().await;
        refresh(s).await;
        // The former broker keeps its port until the relocation ends.
        assert_eq!(exposed(&run.agent, "src"), [BROKER]);
        s.bus.release_held();
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        refresh(s).await;
        assert_eq!(exposed(&run.agent, "src"), Vec::<String>::new());
        assert_eq!(exposed(&run.agent, "dst"), [BROKER]);
        assert_eq!(db::held_paths::list().await.unwrap(), []);
    });
}

/// A strict source that does not open the store's port stops the relocation before anything is staged.
#[laravel::test(app = with_agent::<OK>)]
async fn nats_relocate_fails_when_the_source_does_not_open_the_handoff(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    agent.keep_firewall("src", fake::Node::default());
    agent.firewall("src", |f| f.fails = Some("firewall.apply_failed"));
    announce(&s, &["src"]).await;
    let (status, reply) = relocate(&s, "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    // Nothing was staged, so no agent has a switch to roll back.
    for never in [
        action::BROKER_HANDOFF_STAGE,
        action::HUB_SWITCH_PREPARE,
        action::HUB_SWITCH_ROLLBACK,
        action::BROKER_SOURCE_FENCE,
    ] {
        assert_eq!(count(&agent, never), 0, "{never}");
    }
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    assert_eq!(
        nats_holders().await,
        [("src".to_owned(), "active".to_owned())]
    );
    // Its broker stays open to the fleet.
    agent.firewall("src", |f| f.fails = None);
    refresh(&s).await;
    assert_eq!(exposed(&agent, "src"), [BROKER]);
}

/// The source refuses its fence after the cutover moved the role: the Hub and the fleet still dial its broker, so the source
/// with strict access goes on admitting them although the relocation failed.
#[laravel::test(app = with_agent::<FENCE_REFUSED>)]
async fn nats_relocate_leaves_a_broker_that_was_not_fenced_open(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    for node in ["src", "dst"] {
        agent.keep_firewall(node, fake::Node::default());
    }
    announce(&s, &["src", "dst"]).await;
    let (status, reply) = relocate(&s, "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], "broker.fence_failed", "{done}");
    assert_eq!(
        nats_holders().await,
        [("dst".to_owned(), "active".to_owned())]
    );
    assert!(bdb::get().await.unwrap().is_none(), "the old broker stays");
    assert_eq!(db::held_paths::list().await.unwrap(), []);
    refresh(&s).await;
    // The store no longer moves.
    assert_eq!(exposed(&agent, "src"), [BROKER]);
    assert_eq!(exposed(&agent, "dst"), [BROKER]);
    // Once the destination is the stored broker, nobody dials the former one.
    let url = bdb::BrokerSettings::new(bdb::BrokerOwner::External, URL, URL).unwrap();
    bdb::finish_handoff(&url).await.unwrap();
    refresh(&s).await;
    assert_eq!(exposed(&agent, "src"), Vec::<String>::new());
}

/// The local agentless serving Hub is the source: its side runs in-process on the real handoff primitives (masked,
/// stopped, exported, served, retired) and no order goes to it. The fenced broker never starts again.
#[test]
fn nats_relocate_moves_the_broker_off_the_local_agentless_hub() {
    let run = Restart::new(agent(OK), FakeHost::local);
    let id = run.first(true);
    let source = run.host.source();
    assert!(source.handoff.marked(marker::FENCED));
    assert!(source.handoff.marked(marker::ACCEPTED));
    assert!(h::masked(&source.paths));
    assert!(
        source.handoff.manifest().unwrap().is_some(),
        "the stopped store was exported"
    );

    run.again(async |s| {
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["input"]["local_source"], true, "{done}");
        assert!(
            kinds(&run.agent, SERVING).is_empty(),
            "an order went to the agentless Hub"
        );
        // Every Orbit Agent switched before the fence and confirmed after the restart; none fenced anything.
        for node in ["src", "dst", "hub"] {
            let ran = kinds(&run.agent, node);
            assert!(
                ran.contains(&action::HUB_SWITCH_EXECUTE.to_owned()),
                "{node}: {ran:?}"
            );
            assert!(
                ran.contains(&action::HUB_SWITCH_CONFIRM.to_owned()),
                "{node}: {ran:?}"
            );
        }
        assert_eq!(count(&run.agent, action::BROKER_SOURCE_FENCE), 0);
        assert_eq!(count(&run.agent, action::BROKER_RETIRE), 0);
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );
    });
    let source = run.host.source();
    assert!(source.handoff.marked(marker::RETIRED));
    assert_eq!(source.service.calls(), ["mask", "stop"]);
    assert!(matches!(
        source.handoff.source_restart(),
        SourceRestart::Forbidden(_)
    ));
}

fn with_agent<const MODE: u8>() -> Application {
    crate::app::testing_with(|state| {
        state.bus = Arc::new(
            crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent(MODE)),
        );
    })
}

/// A remote agentless node is no source: no Orbit Agent there could carry out its side.
#[laravel::test(app = with_agent::<OK>)]
async fn nats_relocate_refuses_a_remote_agentless_source(app: Application) {
    let s = state(&app).await;
    fleet(s.bus.agent().unwrap(), false).await;
    db::delete_role("src", "nats").await.unwrap();
    db::insert_node_with_settings(
        "far",
        "203.0.113.9",
        &[],
        &orbit_proto::RoleSettings::default(),
        Some("10.6.0.20"),
        Utc::now(),
    )
    .await
    .unwrap();
    db::sql("UPDATE nodes SET agent = 0 WHERE name = 'far'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    db::set_role("far", "nats", "active", Utc::now())
        .await
        .unwrap();
    let (status, reply) = relocate(&s, "far").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{reply}");
    assert_eq!(
        reply["error"]["code"], "role.relocate_agentless_remote",
        "{reply}"
    );
    assert_eq!(
        nats_holders().await,
        [("far".to_owned(), "active".to_owned())]
    );
    assert!(s.bus.agent().unwrap().runs().is_empty());
}

/// A failure before the cutover rolls back: every agent gets its switch rolled back, nothing is fenced, and the source
/// keeps the role and the broker row stays unwritten.
#[laravel::test(app = with_agent::<EXECUTE_FAILS>)]
async fn nats_relocate_rolls_back_before_the_cutover(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    let (status, reply) = relocate(&s, "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(count(&agent, action::HUB_SWITCH_ROLLBACK), 3);
    assert_eq!(count(&agent, action::BROKER_SOURCE_FENCE), 0);
    assert_eq!(
        nats_holders().await,
        [("src".to_owned(), "active".to_owned())]
    );
    assert!(bdb::get().await.unwrap().is_none());
}

/// The source's retirement fails after the restart; a new request continues forward from the retirement: nothing is
/// installed, staged, fenced or restarted again, and the retirement runs once more.
#[test]
fn nats_relocate_continues_after_a_failed_retirement() {
    let run = Restart::new(agent(RETIRE_FAILS), |_| FakeHost::managed());
    let id = run.first(false);
    run.again(async |s| {
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], "broker.retire_failed", "{done}");
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );

        // The source no longer holds the role: the continuation names it.
        let (status, reply) = relocate(s, "src").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let again = finished(s, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(again["status"], "succeeded", "{again}");
        assert_eq!(count(&run.agent, action::BROKER_RETIRE), 2);
        for once in [action::BROKER_PASSIVE_INSTALL, action::BROKER_SOURCE_FENCE] {
            assert_eq!(count(&run.agent, once), 1, "{once}");
        }
        assert_eq!(count(&run.agent, action::HUB_SWITCH_ROLLBACK), 0);
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );
    });
    assert_eq!(run.host.restarts.load(Ordering::SeqCst), 1);
}

/// A failure after the destination accepts writes (a switch that rolled back at its deadline) fails the Operation
/// and goes no further back: no rollback order, no role removal, the broker row stays, and the fenced local source
/// is never started: not by the failure, not by the restart, not by its retry.
#[test]
fn nats_relocate_never_restarts_a_fenced_source() {
    let run = Restart::new(agent(CONFIRM_FAILS), FakeHost::local);
    let id = run.first(true);
    run.again(async |s| {
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error_code"], "hub_switch.rolled_back", "{done}");
        for never in [action::HUB_SWITCH_ROLLBACK, action::ROLE_REMOVE] {
            assert_eq!(count(&run.agent, never), 0, "{never}");
        }
        assert_eq!(
            bdb::get()
                .await
                .unwrap()
                .map(|b| b.hub_url().to_owned())
                .as_deref(),
            Some(URL)
        );
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );
        // A continuation fails the same way and still starts nothing.
        let (status, reply) = relocate(s, SERVING).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let again = finished(s, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(again["status"], "failed", "{again}");
    });
    let source = run.host.source();
    let calls = source.service.calls();
    assert!(
        !calls.iter().any(|c| matches!(*c, "start" | "unmask")),
        "the fenced source was started: {calls:?}"
    );
    assert!(h::masked(&source.paths));
    assert!(!source.handoff.marked(marker::RETIRED));
    assert!(matches!(
        source.handoff.source_restart(),
        SourceRestart::Forbidden(_)
    ));
    assert_eq!(run.host.restarts.load(Ordering::SeqCst), 1);
}

/// The Hub stops between the cutover commit and the fence: its fence order went out but no answer came, as when
/// it dies with the order in flight. The stored broker still names the old one, which still accepts connections, so
/// the next start dials it (not the stopped destination) and the resumed job fences it again under the same order id,
/// waits for the destination, stores it, and restarts onto it. The third Hub finishes on the destination.
#[test]
fn nats_relocate_resumes_on_the_old_broker_after_a_restart_between_the_cutover_and_the_fence() {
    let run = Restart::new(agent(OK), |_| FakeHost::managed());
    run.agent.hold_kind(action::BROKER_SOURCE_FENCE);
    let app = crate::app::testing_on(&run.path, &run.key, Arc::clone(&run.agent));
    let id = laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        set_test_host(&s, run.host.clone());
        fleet(&run.agent, false).await;
        let (status, reply) = relocate(&s, "src").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        for _ in 0..500 {
            if count(&run.agent, action::BROKER_SOURCE_FENCE) > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(count(&run.agent, action::BROKER_SOURCE_FENCE), 1);
        // Committed: the role moved and the handoff is pending, but the stored broker is still the old one.
        assert_eq!(
            nats_holders().await,
            [("dst".to_owned(), "active".to_owned())]
        );
        assert!(
            bdb::get().await.unwrap().is_none(),
            "the old broker stays stored"
        );
        assert_eq!(
            bdb::handoff()
                .await
                .unwrap()
                .map(|h| h.hub_url().to_owned())
                .as_deref(),
            Some(URL)
        );
        reply["data"]["id"].as_str().unwrap().to_owned()
    }));
    run.agent.hold(false);
    assert_eq!(run.host.restarts.load(Ordering::SeqCst), 0);
    assert_eq!(run.host.waits.load(Ordering::SeqCst), 0);
    // What the next start resolves: the old broker while it answers, the destination only once it is fenced.
    let alive =
        orbit_hub_core::EffectiveBroker::resolve_with(&run.path, None, None, |_| true).unwrap();
    assert_ne!(alive.hub_url(), URL);
    let fenced =
        orbit_hub_core::EffectiveBroker::resolve_with(&run.path, None, None, |_| false).unwrap();
    assert_eq!(fenced.hub_url(), URL);

    // The old broker still answers: the second Hub dials it and fences again.
    run.again_with(
        |_| {},
        async |_| {
            for _ in 0..500 {
                if run.host.restarts.load(Ordering::SeqCst) > 0 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(run.host.restarts.load(Ordering::SeqCst), 1);
            assert_eq!(run.host.waits.load(Ordering::SeqCst), 1);
            assert!(!run.agent.resent().is_empty(), "the fence went out again");
            let stored = bdb::get().await.unwrap().expect("the new broker row");
            assert_eq!(stored.hub_url(), URL);
            assert!(bdb::handoff().await.unwrap().is_none());
        },
    );
    run.again(async |s| {
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(count(&run.agent, action::BROKER_SOURCE_FENCE), 1);
        assert_eq!(count(&run.agent, action::HUB_SWITCH_CONFIRM), 3);
        assert_eq!(count(&run.agent, action::HUB_SWITCH_ROLLBACK), 0);
        assert_eq!(
            kinds(&run.agent, "src").last().unwrap(),
            action::BROKER_RETIRE
        );
    });
    assert_eq!(run.host.restarts.load(Ordering::SeqCst), 1);
}

/// The broker cutover's firewall order names the Hub's role as the node holds it, once per node.
#[laravel::test(app = crate::app::testing)]
async fn the_hub_role_is_found_under_either_name_once_per_node(app: laravel::Application) {
    let _s = state(&app).await;
    let now = Utc::now();
    for (name, host) in [("older", "10.0.0.41"), ("newer", "10.0.0.42")] {
        db::insert_node(name, host, &[], now).await.unwrap();
    }
    db::set_role("older", LEGACY_HUB_ROLE, "active", now)
        .await
        .unwrap();
    db::set_role("older", "hub", "failed", now).await.unwrap();
    db::set_role("newer", "hub", "active", now).await.unwrap();
    assert_eq!(
        super::hub_role_holders().await.unwrap(),
        [
            ("newer".to_owned(), "hub"),
            ("older".to_owned(), LEGACY_HUB_ROLE)
        ]
    );
}

/// systemd stops the `systemctl` that ordered this Hub's restart together with the Hub. Only that is no failure.
#[test]
fn a_restart_order_that_systemd_cuts_off_was_taken() {
    use std::{os::unix::process::ExitStatusExt as _, process::ExitStatus};
    let ordered = |raw| super::restart_ordered(ExitStatus::from_raw(raw));
    assert!(ordered(0));
    assert!(ordered(15));
    // It exited with 1, or was killed for another reason.
    assert!(!ordered(1 << 8));
    assert!(!ordered(9));
}

/// `node` has legacy access and can be switched.
async fn switchable(s: &TestState, node: &str) {
    let agent = s.bus.agent().unwrap();
    db::set_nats_key(node, &format!("synthetic-{node}"))
        .await
        .unwrap();
    db::record_seal_key(node, &agent.seal_key(node))
        .await
        .unwrap();
    agent.keep_firewall(node, fake::Node::default());
    fake::make_switchable(s, node).await;
}

fn switches(agent: &Agent) -> usize {
    let runs = agent.runs();
    let switches = runs.iter().filter(|run| run.params["switch"].is_string());
    switches.count()
}

/// Somebody asks for strict access to the destination while the source stages its store. The broker stands still there, and the relocation
/// goes on until the fleet is on it: the switch comes neither before the fence nor, after the restart of the Hub, before the fleet
/// confirmed and the source let go.
#[test]
fn a_switch_of_the_destination_waits_until_the_fleet_is_on_its_broker() {
    let run = Restart::new(agent(OK), |_| FakeHost::managed());
    let agent = &run.agent;
    let id = run.first_beside(
        false,
        async |s| {
            switchable(s, "dst").await;
            agent.hold_kind(action::BROKER_HANDOFF_STAGE);
        },
        async |s| {
            agent.wait_for_held_receipt().await;
            let switch = fake::ask_for_strict(s, "dst").await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(!switch.began(), "the broker is about to move there");
            agent.hold(false);
            s.bus.release_held();
        },
    );
    assert_eq!(count(agent, action::BROKER_SOURCE_FENCE), 1);
    assert_eq!(switches(agent), 0);

    agent.hold_kind(action::HUB_SWITCH_CONFIRM);
    run.again(async |s| {
        agent.wait_for_held_receipt().await;
        fake::announce_access(s, "dst");
        // The switch that the Hub before the restart had queued waits again, once the node reported.
        let queued =
            "SELECT id FROM operations WHERE kind = 'firewall.access' AND status = 'queued'";
        let queued = db::sql(queued).unwrap().scalar::<String>().await;
        let queued = queued.unwrap().expect("the queued switch");
        let report = fake::report(s, "dst");
        s.node_states.record(report, Utc::now());
        while s.locks.strict_switches() == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let waits = db::get_operation(queued.parse().unwrap()).await.unwrap();
        let waits = waits.unwrap().status;
        assert_eq!(
            waits,
            db::Status::Queued,
            "the relocation has its turn back"
        );
        s.bus.release_held();
        let done = finished(s, &id).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let done = finished(s, &queued).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let at = |found: &dyn Fn(&crate::bus::fake::Run) -> bool| runs.iter().rposition(found);
        let confirmed = at(&|run| run.kind == action::HUB_SWITCH_CONFIRM);
        assert!(confirmed.unwrap() < at(&|run| run.params["switch"].is_string()).unwrap());
    });
}

/// The switch of one of the two nodes was first. No order about the broker goes anywhere before that is over. Then an operator's deny there
/// ends the relocation, and the broker serves as before.
#[laravel::test(app = with_agent::<OK>)]
async fn a_relocation_of_the_broker_waits_for_the_switch_of_either_node(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    for node in ["src", "dst"] {
        switchable(&s, node).await;
    }
    for (node, port, source) in [("src", "4290", DESTINATION), ("dst", "4222", "any")] {
        let rule = db::firewall::NewRule {
            node,
            action: "deny",
            port,
            protocol: "tcp",
            source,
            label: None,
        };
        let rule = db::firewall::insert(&rule, Utc::now()).await.unwrap();
        let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
        let query = db::sql(hold).unwrap().bind(rule);
        query.statement().await.unwrap();
        orbit_hub_core::firewall::snapshot::deliver(&s, node)
            .await
            .unwrap();
        let switch = fake::queue_strict(&s, node).await;
        let (status, reply) = relocate(&s, "src").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        fake::until_waiting(1).await;
        let about = |run: &&crate::bus::fake::Run| !run.kind.starts_with("firewall.");
        let told = || agent.runs().iter().filter(about).count();
        assert_eq!(told(), 0, "{node}: {:?}", agent.runs());
        assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
        let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
        assert_eq!(told(), 0, "{node}: {:?}", agent.runs());
        assert_eq!(
            nats_holders().await,
            [("src".to_owned(), "active".to_owned())]
        );
        assert!(bdb::handoff().await.unwrap().is_none());
    }
}

/// The source refused its fence after the cutover, so its broker serves and the relocation gave its ways back. Somebody asks for strict
/// access to the destination then. The request that continues the relocation fences nothing before that is over, and nothing at all while
/// an operator denies the new broker.
#[laravel::test(app = with_agent::<FENCE_REFUSED>)]
async fn a_continued_relocation_of_the_broker_waits_for_a_switch_before_the_fence(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    switchable(&s, "dst").await;
    let relocated = async |code: &str| {
        let (status, reply) = relocate(&s, "src").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
        let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["error_code"], code, "{done}");
    };
    relocated("broker.fence_failed").await;
    let fences = || count(&agent, action::BROKER_SOURCE_FENCE);
    assert_eq!(fences(), 1);

    let rule = db::firewall::NewRule {
        node: "dst",
        action: "deny",
        port: "4222",
        protocol: "tcp",
        source: "any",
        label: None,
    };
    let rule = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
    let query = db::sql(hold).unwrap().bind(rule);
    query.statement().await.unwrap();
    let switch = fake::queue_strict(&s, "dst").await;
    let (status, reply) = relocate(&s, "src").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{reply}");
    fake::until_waiting(1).await;
    assert_eq!(fences(), 1);
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = finished(&s, reply["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(fences(), 1, "the old broker serves");

    db::firewall::delete(rule).await.unwrap();
    refresh(&s).await;
    relocated("broker.fence_failed").await;
    assert_eq!(fences(), 2);
}

/// A relocation from `src` to `dst` as a Hub of an earlier release left it: it recorded how far it got, and no admission to either node.
/// With `cut_over` the role has moved, and the source is yet to be fenced.
async fn left_by_an_earlier_hub(cut_over: bool) -> db::Operation {
    let left = if cut_over {
        Left::CutOver
    } else {
        Left::Installed
    };
    left_with(left, super::SWITCH_WINDOW).await
}

/// How far the earlier Hub got.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Left {
    Installed,
    /// The fleet was told to switch.
    Executed,
    CutOver,
    Fenced,
}

/// [`left_by_an_earlier_hub`] after `left`, with a handoff that stays authorized for `window` from now.
async fn left_with(left: Left, window: chrono::Duration) -> db::Operation {
    let input = json!({
        "role": "nats", "from": "src", "local_source": false,
        "source_address": "10.6.0.10", "destination_address": DESTINATION,
        "broker_url": URL, "agents": ["dst", "hub", "src"],
    });
    let kind = orbit_hub_core::operations::kinds::ROLE_RELOCATE;
    let op = crate::operations::record("dst", kind, input).await.unwrap();
    let deadline = json!({"deadline": Utc::now() + window});
    let (none, target) = (json!({}), json!({"changed": true, "running": false}));
    let mut steps = vec![
        ("target.preparing", none.clone()),
        ("broker.installed", target),
    ];
    if left >= Left::Executed {
        steps.extend([
            ("broker.window", deadline),
            ("broker.source_staged", json!({"certificate_sha256": CERT})),
            ("broker.destination_staged", none.clone()),
            ("broker.switch_prepared", none.clone()),
            ("broker.switch_executed", none),
        ]);
    }
    if left >= Left::CutOver {
        let moved = json!({"role": "nats", "from": "src", "to": "dst"});
        steps.push(("cutover", moved));
        db::delete_role("src", "nats").await.unwrap();
        db::set_role("dst", "nats", "active", Utc::now())
            .await
            .unwrap();
        let broker = bdb::BrokerSettings::new(bdb::BrokerOwner::External, URL, URL).unwrap();
        bdb::begin_handoff(op.id, &broker).await.unwrap();
    }
    if left == Left::Fenced {
        steps.push(("broker.fenced", json!({"answered": false})));
    }
    for (step, result) in steps {
        db::put_operation_step(op.id, step, &result, Utc::now())
            .await
            .unwrap();
    }
    op
}

const HANDOFF_ORDERS: [&str; 4] = [
    action::BROKER_HANDOFF_STAGE,
    action::HUB_SWITCH_PREPARE,
    action::HUB_SWITCH_EXECUTE,
    action::BROKER_SOURCE_FENCE,
];

/// This Hub goes on with a relocation of an earlier one while somebody asked for strict access to `node`. It does not count as admitted for
/// what it did before: nothing is staged, switched or fenced until that is over, and nothing at all after the operator's deny there. The old
/// broker serves.
async fn an_earlier_relocation_waits_for_a_switch(app: Application, node: &str, cut_over: bool) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    set_test_host(&s, FakeHost::managed());
    fleet(&agent, false).await;
    switchable(&s, node).await;
    let (port, source) = match node {
        "src" => ("4290", DESTINATION),
        _ => ("4222", "any"),
    };
    let rule = db::firewall::NewRule {
        node,
        action: "deny",
        port,
        protocol: "tcp",
        source,
        label: None,
    };
    let rule = db::firewall::insert(&rule, Utc::now()).await.unwrap();
    let hold = "UPDATE firewall_rules SET status = 'active', held = 1 WHERE id = ?1";
    let query = db::sql(hold).unwrap().bind(rule);
    query.statement().await.unwrap();
    orbit_hub_core::firewall::snapshot::deliver(&s, node)
        .await
        .unwrap();
    let op = left_by_an_earlier_hub(cut_over).await;
    let switch = fake::queue_strict(&s, node).await;
    crate::operations::resume(&s).await.unwrap();
    fake::until_waiting(1).await;
    let told = || HANDOFF_ORDERS.map(|kind| count(&agent, kind));
    assert_eq!(told(), [0; 4], "{:?}", agent.runs());
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = finished(&s, &op.id.to_string()).await;
    assert_eq!(done["error_code"], paths::NOT_OPEN, "{done}");
    assert_eq!(told(), [0; 4], "{:?}", agent.runs());
    assert!(bdb::get().await.unwrap().is_none(), "the old broker stays");
    let holder = if cut_over { "dst" } else { "src" };
    assert_eq!(
        nats_holders().await,
        [(holder.to_owned(), "active".to_owned())]
    );
}

#[laravel::test(app = with_agent::<OK>)]
async fn an_earlier_relocation_waits_for_the_switch_of_its_destination(app: Application) {
    an_earlier_relocation_waits_for_a_switch(app, "dst", false).await;
}

#[laravel::test(app = with_agent::<OK>)]
async fn an_earlier_relocation_waits_for_the_switch_of_its_source(app: Application) {
    an_earlier_relocation_waits_for_a_switch(app, "src", false).await;
}

#[laravel::test(app = with_agent::<OK>)]
async fn an_earlier_relocation_waits_for_a_switch_before_its_fence(app: Application) {
    an_earlier_relocation_waits_for_a_switch(app, "dst", true).await;
}

/// The other way round: this Hub went on first. A switch of the destination that somebody asks for while the source stages, or while it is
/// fenced, waits until the fleet is on the new broker and this Hub starts again, and the next one has the admission on record.
async fn an_earlier_relocation_keeps_its_turn(app: Application, held: &str, cut_over: bool) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let host = FakeHost::managed();
    set_test_host(&s, host.clone());
    fleet(&agent, false).await;
    switchable(&s, "dst").await;
    let op = left_by_an_earlier_hub(cut_over).await;
    agent.hold_kind(held);
    crate::operations::resume(&s).await.unwrap();
    agent.wait_for_held_receipt().await;
    let switch = fake::ask_for_strict(&s, "dst").await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!switch.began(), "the broker is about to move there");
    agent.hold(false);
    s.bus.release_held();
    for _ in 0..500 {
        if host.restarts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(host.restarts.load(Ordering::SeqCst), 1);
    assert_eq!(count(&agent, action::BROKER_SOURCE_FENCE), 1);
    assert_eq!(host.waits.load(Ordering::SeqCst), 1, "the new one serves");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(!switch.began());
    let admitted = db::firewall::admitted_paths(op.id).await.unwrap();
    let mut nodes = Vec::new();
    for node in ["src", "dst"] {
        nodes.push(db::get_node(node).await.unwrap().unwrap().id);
    }
    assert!(nodes.iter().all(|node| admitted.contains(node)));
}

#[laravel::test(app = with_agent::<OK>)]
async fn an_earlier_relocation_keeps_its_turn_from_the_staging_on(app: Application) {
    an_earlier_relocation_keeps_its_turn(app, action::BROKER_HANDOFF_STAGE, false).await;
}

#[laravel::test(app = with_agent::<OK>)]
async fn an_earlier_relocation_keeps_its_turn_from_the_fence_on(app: Application) {
    an_earlier_relocation_keeps_its_turn(app, action::BROKER_SOURCE_FENCE, true).await;
}

/// The switch lets everything through, and is over only after the handoff's deadline: no destination may start its broker by then, however
/// valid the stage was when this Hub went on. The source is not fenced, the passive broker is not promoted, and the fleet keeps the one that
/// serves.
async fn a_handoff_that_expired_during_the_wait_fences_nothing(app: Application, left: Left) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let host = FakeHost::managed();
    set_test_host(&s, host.clone());
    fleet(&agent, false).await;
    switchable(&s, "dst").await;
    let window = chrono::Duration::seconds(2);
    let ends = Utc::now() + window;
    let op = left_with(left, window).await;
    let switch = fake::queue_strict(&s, "dst").await;
    crate::operations::resume(&s).await.unwrap();
    fake::until_waiting(1).await;
    assert!(Utc::now() < ends, "it was valid when the wait began");
    while Utc::now() <= ends + chrono::Duration::milliseconds(200) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(switch.ends(&s).await.status, db::Status::Succeeded);
    let done = finished(&s, &op.id.to_string()).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert_eq!(done["error_code"], super::EXPIRED, "{done}");

    assert_eq!(count(&agent, action::BROKER_SOURCE_FENCE), 0);
    assert_eq!(count(&agent, action::BROKER_RETIRE), 0);
    let asked = [&host.waits, &host.restarts].map(|asked| asked.load(Ordering::SeqCst));
    assert_eq!(asked, [0, 0], "nobody turns to the passive broker");
    assert!(
        bdb::get().await.unwrap().is_none(),
        "the stored broker stays"
    );
    let holder = if left == Left::CutOver { "dst" } else { "src" };
    assert_eq!(
        nats_holders().await,
        [(holder.to_owned(), "active".to_owned())]
    );
    // The source stays on record as the broker that the fleet dials.
    let former = bdb::handoff_source().await.unwrap();
    assert_eq!(former, (left == Left::CutOver).then(|| "src".to_owned()));
}

#[laravel::test(app = with_agent::<OK>)]
async fn a_handoff_that_expired_during_the_wait_does_not_fence_the_source(app: Application) {
    a_handoff_that_expired_during_the_wait_fences_nothing(app, Left::CutOver).await;
}

/// Before the cutover the whole relocation goes back.
#[laravel::test(app = with_agent::<OK>)]
async fn a_handoff_that_expired_during_the_wait_does_not_move_the_role(app: Application) {
    a_handoff_that_expired_during_the_wait_fences_nothing(app, Left::Executed).await;
}

/// The source was fenced already when its Hub stopped, so only the destination can serve. The next one waits for no switch and looks at no
/// deadline before it turns to that.
#[laravel::test(app = with_agent::<OK>)]
async fn a_relocation_past_its_fence_goes_on_after_the_deadline(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap().clone();
    let host = FakeHost::managed();
    set_test_host(&s, host.clone());
    fleet(&agent, false).await;
    switchable(&s, "dst").await;
    left_with(Left::Fenced, chrono::Duration::seconds(-60)).await;
    let _switch = fake::queue_strict(&s, "dst").await;
    crate::operations::resume(&s).await.unwrap();
    for _ in 0..500 {
        if host.restarts.load(Ordering::SeqCst) > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let asked = [&host.waits, &host.restarts].map(|asked| asked.load(Ordering::SeqCst));
    assert_eq!(asked, [1, 1]);
    assert_eq!(count(&agent, action::BROKER_SOURCE_FENCE), 0, "not again");
    let stored = bdb::get().await.unwrap().expect("the new broker");
    assert_eq!(stored.hub_url(), URL);
}
