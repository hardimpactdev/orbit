//! A fleet of fake Agents that take CLIs, change the AI Router and send messages. The Hub, its database, the sealed
//! orders and the Agents' journals are real, so a restart is a second Hub on the same file.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use laravel::Application;
use laravel::crypt::{Cipher, Encrypter};
use orbit_extension::HostResult;
use orbit_proto::{
    ActionError,
    conn::MESSAGE_FAILED,
    provider_cli::{HostUse, INSTALL_FAILED, Report},
};

use super::*;
use crate::api::tests::{TestState, finished, state};
use crate::bus::fake::Agent;

const FIRST: &str = "alpha";
const OTHER: &str = "beta";
const LAPTOP: &str = "laptop";
const SERVICES: &str = "services";

/// The AI Router extension as the rollout sees it.
pub(crate) struct Models(pub &'static dyn Extension);

#[derive(Default)]
struct World {
    /// What happened, in order: `router <version>`, `clis <node> <version>`, `message <cli> <model>`, `release <model>`.
    log: Vec<String>,
    /// The set each machine holds.
    held: BTreeMap<String, ApprovedSet>,
    /// Machines that cannot install the set with this Claude version.
    broken: BTreeSet<(String, String)>,
    /// The code every message fails with.
    message: Option<&'static str>,
    router_fails: bool,
    unreleased: Vec<ApprovedModel>,
    /// Machines whose Conn Server cannot send a message.
    unable: BTreeSet<String>,
    /// Specific `(node, cli)` pairs whose Conn Server cannot send a message.
    unable_clis: BTreeSet<(String, String)>,
    /// Agents from before the reports carried the whole set.
    digest_only: BTreeSet<String>,
    /// Updated Agents that never got a set. They name only the versions an earlier build installed.
    setless: BTreeSet<String>,
    /// Agents from before the reports named provider CLIs.
    silent: BTreeSet<String>,
}

const ROUTER_URL: &str = "http://router.test:8317";

struct Router(Arc<Mutex<World>>);

impl Extension for Router {
    fn slug(&self) -> &'static str {
        "ai-router"
    }
    fn description(&self) -> &'static str {
        "The rollout's stand-in."
    }
    fn unreleased_models<'a>(
        &'a self,
        _: &'a ApprovedModels,
    ) -> BoxFuture<'a, HostResult<Option<Vec<ApprovedModel>>>> {
        Box::pin(async { Ok(Some(self.0.lock().unwrap().unreleased.clone())) })
    }
    fn ai_router_url(&self) -> BoxFuture<'_, HostResult<Option<String>>> {
        Box::pin(async { Ok(Some(ROUTER_URL.to_owned())) })
    }
    fn release_model<'a>(&'a self, model: &'a ApprovedModel) -> BoxFuture<'a, HostResult<bool>> {
        Box::pin(async move {
            let mut world = self.0.lock().unwrap();
            if !model.offered {
                return Ok(false);
            }
            world.log.push(format!("release {}", model.model));
            world.unreleased.retain(|m| m != model);
            Ok(true)
        })
    }
}

fn report(world: &World, node: &str) -> NodeState {
    let set = &world.held[node];
    let failed = world
        .broken
        .contains(&(node.to_owned(), set.claude.version.clone()));
    let mut report = Report {
        approved: Some(set.digest()),
        held: (!world.digest_only.contains(node)).then(|| Box::new(set.clone())),
        active: set.versions(),
        failed: failed.then(|| INSTALL_FAILED.to_owned()),
        host: (node != OTHER).then_some(HostUse::Managed),
    };
    if failed {
        report.active.clear();
    }
    if world.setless.contains(node) {
        report.approved = None;
        report.held = None;
    }
    let report = (!world.silent.contains(node)).then_some(report);
    let roles = if matches!(node, OTHER | LAPTOP) {
        json!({"app-dev": {"planned": "p", "applied": "p", "drift": []}})
    } else {
        json!({})
    };
    serde_json::from_value(json!({
        "node": node, "observed_at": Utc::now(), "roles": roles, "tools": {}, "settings": "s",
        "role_settings": orbit_proto::RoleSettings::default().digest(),
        "provider_clis": report,
    }))
    .unwrap()
}

fn act(world: &Mutex<World>, node: &str, kind: &str, params: &Value) -> Result<Value, ActionError> {
    let mut world = world.lock().unwrap();
    match kind {
        action::NODE_CONVERGE => {
            // An order without a set leaves the machine's CLIs alone.
            if !params["provider_clis"].is_null() {
                let set: ApprovedSet =
                    serde_json::from_value(params["provider_clis"].clone()).unwrap();
                world
                    .log
                    .push(format!("clis {node} {}", set.claude.version));
                world.held.insert(node.to_owned(), set);
                world.setless.remove(node);
            }
            let roles: serde_json::Map<String, Value> = params["roles"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| (r.as_str().unwrap().into(), json!({"status": "converged"})))
                .collect();
            Ok(json!({"roles": roles, "state": report(&world, node)}))
        }
        action::TOOL_UPDATE => {
            let version = params["desired_version"].as_str().unwrap().to_owned();
            if world.router_fails && version != EARLIER {
                return Err(ActionError::coded(
                    "tool.upgrade_rolled_back",
                    "the new router did not start",
                ));
            }
            world.log.push(format!("router {version}"));
            Ok(json!({"status": "installed", "installed_version": version}))
        }
        action::CONN_MESSAGE => {
            assert_eq!(params["environment_id"], format!("env-{node}"));
            assert_eq!(params["router"], ROUTER_URL);
            let cli = params["cli"].as_str().unwrap();
            if world.unable.contains(node)
                || world
                    .unable_clis
                    .contains(&(node.to_owned(), cli.to_owned()))
            {
                world.log.push(format!("unable {node}"));
                return Err(ActionError::coded(
                    MESSAGE_UNAVAILABLE,
                    "The grok provider is turned off.",
                ));
            }
            world.log.push(format!(
                "message {} {}",
                params["cli"].as_str().unwrap(),
                params["model"].as_str().unwrap()
            ));
            match world.message {
                Some(code) => Err(ActionError::coded(code, "token=synthetic-secret refused")),
                None => Ok(json!({})),
            }
        }
        rpc::kind::NODE_DOCTOR => Ok(json!(report(&world, node))),
        "operation.cancel" => Ok(json!(rpc::CancelOrderReply::Signaled)),
        _ => Ok(json!({"applied": true})),
    }
}

/// The earlier AI Router and Claude version.
const EARLIER: &str = "0.0.1";

fn earlier() -> ApprovedSet {
    let mut set = ApprovedSet::core().without_linux_arm64();
    set.claude.version = EARLIER.into();
    set
}

fn model(id: &str) -> ApprovedModel {
    ApprovedModel {
        provider: "codex".into(),
        family: "sol".into(),
        model: id.into(),
        offered: true,
    }
}

/// The extension's stand-in with `new` still to release, for a test of another part that needs a rollout.
pub(crate) fn unreleased_model(id: &str) -> (Models, impl Fn() -> bool + Send + Sync + use<>) {
    let world = Arc::new(Mutex::new(World {
        unreleased: vec![model(id)],
        ..World::default()
    }));
    let router: &'static Router = Box::leak(Box::new(Router(Arc::clone(&world))));
    (Models(router), move || {
        world.lock().unwrap().unreleased.is_empty()
    })
}

struct Fleet {
    _dir: tempfile::TempDir,
    path: std::path::PathBuf,
    key: String,
    agent: Arc<Agent>,
    world: Arc<Mutex<World>>,
    /// The extension registry lives as long as the process, and so does its stand-in.
    router: &'static Router,
}

impl Fleet {
    fn new() -> Self {
        let (dir, path) = crate::app::test_database();
        let world = Arc::new(Mutex::new(World::default()));
        let seen = Arc::clone(&world);
        Self {
            _dir: dir,
            path,
            key: Encrypter::generate_key(Cipher::Aes256Cbc),
            agent: Agent::new_with_node(move |node, kind, params| act(&seen, node, kind, params)),
            router: Box::leak(Box::new(Router(Arc::clone(&world)))),
            world,
        }
    }

    /// Runs `work` on a Hub that starts on this fleet's database, then stops it.
    fn hub<T>(&self, work: impl AsyncFnOnce(&TestState) -> T) -> T {
        let router = self.router;
        let app: Application = crate::app::testing_on_builder(
            &self.path,
            &self.key,
            Arc::clone(&self.agent),
            Arc::default(),
            |_| {},
        )
        .with_services(move |services| {
            services.instance(Models(router));
        })
        .create();
        laravel::testing::__run(app.scope(async || {
            let s = state(&app).await;
            let enrolled: Vec<String> = self.world.lock().unwrap().held.keys().cloned().collect();
            for node in &enrolled {
                if s.presence.is_online(node) {
                    let state = report(&self.world.lock().unwrap(), node);
                    s.node_states.record(state, Utc::now());
                }
            }
            work(&s).await
        }))
    }

    /// Every machine runs the earlier versions. The laptop is offline.
    async fn enroll(&self, s: &TestState) {
        for node in [FIRST, OTHER, LAPTOP, SERVICES] {
            db::insert_node(node, "10.0.0.5", &[], Utc::now())
                .await
                .unwrap();
            db::sql("UPDATE nodes SET platform = 'linux' WHERE name = ?1")
                .unwrap()
                .bind(node)
                .update()
                .await
                .unwrap();
            db::record_seal_key(node, &self.agent.seal_key(node))
                .await
                .unwrap();
            if node != OTHER {
                db::conn::upsert_node_env(
                    node,
                    &format!("env-{node}"),
                    node,
                    "https://conn.test",
                    "sealed",
                    None,
                    None,
                    Utc::now(),
                )
                .await
                .unwrap();
            }
            self.world
                .lock()
                .unwrap()
                .held
                .insert(node.into(), earlier());
            if node != LAPTOP {
                self.online(s, node).await;
            }
        }
        for node in [OTHER, LAPTOP] {
            db::set_role(node, "app-dev", "active", Utc::now())
                .await
                .unwrap();
        }
        db::tools::insert(
            &db::tools::NewTool {
                node: SERVICES,
                manager: "release",
                package: "cli-proxy-api",
                desired_version: Some(EARLIER),
                version_constraint: None,
                apt_repository_id: None,
                release: Some(&db::tools::Release {
                    url: orbit_core_yaml::approved::ai_router_url(EARLIER),
                    sha256: "ab".repeat(32),
                    source: "cli-proxy-api".into(),
                    unit: None,
                    manifest: None,
                }),
                status: "installed",
                installed_version: Some(EARLIER),
                owned: true,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        approval::store(&Approval {
            clis: Some(earlier()),
            ..Approval::default()
        })
        .await
        .unwrap();
    }

    async fn online(&self, s: &TestState, node: &str) {
        crate::presence::test_seen(node, "0.1.0", Utc::now())
            .await
            .unwrap();
        s.node_states
            .record(report(&self.world.lock().unwrap(), node), Utc::now());
    }

    fn log(&self) -> Vec<String> {
        self.world.lock().unwrap().log.clone()
    }

    fn held(&self, node: &str) -> String {
        self.world.lock().unwrap().held[node].claude.version.clone()
    }
}

async fn rollout(s: &TestState) -> Uuid {
    start(s, Target::core())
        .await
        .unwrap()
        .expect("versions differ")
        .id
}

async fn router() -> String {
    routers().await.unwrap()[0]
        .installed_version
        .clone()
        .unwrap()
}

/// The kinds of the alerts raised so far.
async fn alerts() -> Vec<String> {
    db::sql("SELECT json_extract(properties, '$.kind') || ': ' || message FROM activities WHERE command = 'release:alert'")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| row.try_get(0).unwrap())
        .collect()
}

/// Waits for `check` while the rollout runs.
pub(crate) async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..400 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("never saw {what}");
}

fn now_versions() -> (String, String) {
    let target = Target::core();
    (target.clis.claude.version, target.ai_router.version)
}

/// What a whole rollout of a new router, a new Claude CLI and one new Codex model does, in order.
fn whole() -> Vec<String> {
    let (claude, router) = now_versions();
    let covered = Target::core().models["claude"]
        .values()
        .next()
        .unwrap()
        .clone();
    vec![
        format!("router {router}"),
        format!("clis {FIRST} {claude}"),
        format!("message claude {covered}"),
        "message codex gpt-9-sol".into(),
        format!("clis {OTHER} {claude}"),
        format!("clis {SERVICES} {claude}"),
        "release gpt-9-sol".into(),
    ]
}

#[test]
fn adding_arm_downloads_keeps_existing_orders_and_template_digests_stable() {
    let fleet = Fleet::new();
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        // An older version must go through the ordinary rollout.
        assert!(baseline(s).await.unwrap());
        assert_eq!(approval::load().await.unwrap().clis, Some(earlier()));

        let full = ApprovedSet::core();
        let pair = full.clone().without_linux_arm64();
        approval::store(&Approval {
            clis: Some(pair.clone()),
            rolled_out: true,
            ..Approval::default()
        })
        .await
        .unwrap();
        assert!(baseline(s).await.unwrap());
        let approved = approval::load().await.unwrap();
        assert_eq!(approved.clis.as_ref(), Some(&full));
        assert_eq!(approved.template_digest(), Some(pair.digest()));
        let mut node = db::get_node(FIRST).await.unwrap().unwrap();
        assert_eq!(approved.of(&node).as_ref(), Some(&pair));
        node.settings.linux_architecture =
            Some(orbit_proto::role_settings::LinuxArchitecture::Aarch64);
        assert_eq!(approved.of(&node).as_ref(), Some(&full));
        node.platform = "macos".into();
        assert_eq!(approved.of(&node).as_ref(), Some(&pair));
        assert!(fleet.log().is_empty());
    });
}

#[test]
fn a_rollout_goes_router_first_machine_messages_fleet_models() {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().unreleased = vec![model("gpt-9-sol")];
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["node"], "*");
        assert_eq!(done["result"]["offline"], json!([LAPTOP]));
        let phases: Vec<(String, String)> = done["progress"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                (
                    p["phase"].as_str().unwrap().into(),
                    p["state"].as_str().unwrap().into(),
                )
            })
            .filter(|(phase, _): &(String, String)| !phase.contains(':'))
            .collect();
        let order: Vec<_> = phases.iter().map(|(phase, _)| phase.as_str()).collect();
        assert_eq!(
            order,
            [
                "ai-router",
                "first-machine",
                "messages",
                "machines",
                "models"
            ]
        );
        assert!(
            phases.iter().all(|(_, state)| state == "done"),
            "{phases:?}"
        );

        let mut log = fleet.log();
        // The rest of the fleet converges at once.
        log[4..6].sort();
        assert_eq!(log, whole());
        assert!(alerts().await.is_empty());
        let approval = approval::load().await.unwrap();
        assert_eq!(approval.clis, Some(ApprovedSet::core()));
        assert_eq!(
            (approval.first, approval.previous, approval.stopped),
            (None, None, None)
        );

        // Equal versions start nothing.
        assert!(start(s, Target::core()).await.unwrap().is_none());

        // The laptop missed it. Its next Instance finds the approved CLIs, before any converge of its own.
        assert_eq!(fleet.held(LAPTOP), EARLIER);
        fleet.online(s, LAPTOP).await;
        let failing = (LAPTOP.to_owned(), now_versions().0);
        fleet.world.lock().unwrap().broken.insert(failing);
        // A failed download fails no role, and the earlier CLI still runs: no work may start on it.
        let refused = operations::converge::converge_runtimes(s, LAPTOP, None).await;
        assert_eq!(refused.unwrap_err().code(), INSTALL_FAILED);
        assert!(s.node_states.provider_clis_failed(LAPTOP));
        fleet.world.lock().unwrap().broken.clear();
        operations::converge::converge_runtimes(s, LAPTOP, None)
            .await
            .unwrap();
        assert!(!s.node_states.provider_clis_failed(LAPTOP));
        assert_eq!(fleet.held(LAPTOP), now_versions().0);
    });
}

/// The Hub stops while each step's order is with a machine, and a new one continues.
#[test]
fn a_restart_in_any_step_continues_and_repeats_nothing() {
    for (kind, nth) in [
        (action::TOOL_UPDATE, 1),
        (action::NODE_CONVERGE, 1),
        (action::CONN_MESSAGE, 1),
        (action::CONN_MESSAGE, 2),
        (action::NODE_CONVERGE, 2),
    ] {
        let fleet = Fleet::new();
        fleet.world.lock().unwrap().unreleased = vec![model("gpt-9-sol")];
        fleet.agent.hold_nth_kind(kind, nth);
        let id = fleet.hub(async |s| {
            fleet.enroll(s).await;
            let id = rollout(s).await;
            fleet.agent.wait_for_held_receipt().await;
            id
        });
        fleet.agent.hold(false);
        fleet.agent.drain_pending();
        fleet.hub(async |s| {
            operations::resume(s).await.unwrap();
            let done = finished(s, &id.to_string()).await;
            assert_eq!(done["status"], "succeeded", "{kind} {nth}: {done}");
            assert_eq!(router().await, now_versions().1);
        });
        let mut log = fleet.log();
        if kind == action::TOOL_UPDATE {
            // `tool.update` is a short Operation: it ends interrupted and runs again, to the same version.
            assert_eq!(log.remove(0), whole()[0]);
        }
        log[4..6].sort();
        assert_eq!(log, whole(), "{kind} {nth}");
    }
}

#[test]
fn a_failed_or_timed_out_message_restores_the_first_step_and_is_not_tried_again() {
    for code in [MESSAGE_FAILED, "operation.timed_out"] {
        let fleet = Fleet::new();
        {
            let mut world = fleet.world.lock().unwrap();
            world.message = Some(code);
            world.unreleased = vec![model("gpt-9-sol")];
        }
        fleet.hub(async |s| {
            fleet.enroll(s).await;
            let done = finished(s, &rollout(s).await.to_string()).await;
            assert_eq!(done["status"], "failed", "{done}");
            assert_eq!(done["error_code"], "provider.message_failed");
            assert_eq!(
                done["error"]
                    .as_str()
                    .unwrap()
                    .matches("provider.message_failed")
                    .count(),
                1
            );
            assert!(!done.to_string().contains("synthetic-secret"), "{done}");
            assert_eq!(router().await, EARLIER);
            let raised = alerts().await;
            assert_eq!(raised.len(), 1, "{raised:?}");
            assert!(
                raised[0].starts_with("provider_rollout_stopped: claude on alpha"),
                "{raised:?}"
            );
            assert!(!raised[0].contains("synthetic-secret"));
        });
        let restored = |fleet: &Fleet| {
            let log = fleet.log();
            assert_eq!(fleet.held(FIRST), EARLIER);
            assert!(
                !log.iter().any(|entry| entry.starts_with("release")),
                "{log:?}"
            );
            assert!(
                !log.iter()
                    .any(|entry| entry.contains(OTHER) || entry.contains(SERVICES)),
                "{log:?}"
            );
        };
        restored(&fleet);

        // Neither a Hub restart, its regular passes nor a converge of the machine brings the stopped set back.
        fleet.hub(async |s| {
            operations::resume(s).await.unwrap();
            assert!(start(s, Target::core()).await.unwrap().is_none());
            reconcile(s, &mut Retries::new()).await;
            let admitted =
                api::transaction(async || api::converge::admit_node(s, FIRST, None, true).await)
                    .await
                    .unwrap();
            let id = admitted.operation.id;
            admitted.start(s);
            assert_eq!(finished(s, &id.to_string()).await["status"], "succeeded");
            assert_eq!(alerts().await.len(), 1);
            // Core YAML names other versions: those are tried.
            let mut other = Target::core();
            other.ai_router.version = "9.9.9".into();
            assert!(start(s, other).await.unwrap().is_some());
        });
        restored(&fleet);
    }
}

#[test]
fn a_router_that_rolls_back_stops_before_any_machine() {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().router_fails = true;
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let done = finished(s, &rollout(s).await.to_string()).await;
        assert_eq!(done["error_code"], "tool.upgrade_rolled_back", "{done}");
        assert_eq!(router().await, EARLIER);
        assert!(fleet.log().is_empty(), "{:?}", fleet.log());
        assert_eq!(alerts().await.len(), 1);
    });
}

/// The first machine cannot send, such as with an older Conn Server or a provider that is off. The next one proves the
/// versions, and the first goes back to the fleet's set until then.
#[test]
fn a_machine_that_cannot_send_gives_way_to_the_next_one() {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().unable.insert(FIRST.into());
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        fleet.agent.hold_nth_kind(action::CONN_MESSAGE, 2);
        let id = rollout(s).await;
        fleet.agent.wait_for_held_receipt().await;
        eventually("the first machine's return", async || {
            reconcile(s, &mut Retries::new()).await;
            fleet.held(FIRST) == EARLIER
        })
        .await;
        fleet.agent.hold(false);
        s.bus.release_held();
        assert_eq!(finished(s, &id.to_string()).await["status"], "succeeded");
        let messages: Vec<_> = fleet
            .log()
            .into_iter()
            .filter(|e| e.starts_with("message") || e.starts_with("unable"))
            .collect();
        assert_eq!(messages.len(), 2, "{messages:?}");
        assert_eq!(messages[0], format!("unable {FIRST}"));
        assert!(alerts().await.is_empty());
    });
}

#[test]
fn versions_no_machine_can_prove_wait_and_ask_for_a_person_once() {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().unable = [FIRST, SERVICES].map(Into::into).into();
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        eventually("a second round on the pinned canary", async || {
            let log = fleet.log();
            let tries = |node| {
                log.iter()
                    .filter(|e| **e == format!("unable {node}"))
                    .count()
            };
            tries(FIRST) == 1 && tries(SERVICES) > 1 && fleet.held(FIRST) == EARLIER
        })
        .await;
        let log = fleet.log();
        let tries = |node| {
            log.iter()
                .filter(|e| **e == format!("unable {node}"))
                .count()
        };
        assert_eq!(tries(FIRST), 1, "{log:?}");
        assert!(tries(SERVICES) > 1, "{log:?}");
        // Only the initial round converges the canary (`alpha` up, then `alpha` back and
        // `services` up concurrently); retries stay pinned on `services` with no further converges.
        let mut converges: Vec<_> = log
            .iter()
            .filter(|e| e.starts_with("clis "))
            .cloned()
            .collect();
        assert_eq!(converges.len(), 3, "{log:?}");
        converges[1..].sort();
        let mut expected = [
            format!("clis {FIRST} {}", now_versions().0),
            format!("clis {FIRST} {EARLIER}"),
            format!("clis {SERVICES} {}", now_versions().0),
        ];
        expected[1..].sort();
        assert_eq!(converges, expected, "{log:?}");
        let raised = alerts().await;
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(
            raised[0].starts_with("provider_rollout_no_sender")
                && raised[0].contains("turned off")
                && raised[0].contains(SERVICES),
            "{raised:?}"
        );
        assert!(!log.iter().any(|e| e.contains(OTHER)));
        // The versions are not to blame: they go on once a machine can send.
        fleet.world.lock().unwrap().unable.clear();
        assert_eq!(finished(s, &id.to_string()).await["status"], "succeeded");
    });
}

#[test]
fn no_sender_persists_across_hub_restarts_without_re_converging_the_fleet() {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().unable = [FIRST, SERVICES].map(Into::into).into();
    let id = fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        eventually("persisted no-sender state after round 1", async || {
            let Some(recorded) = db::operation_step(id, STEP_NO_SENDER).await.unwrap() else {
                return false;
            };
            let saved: NoSender = serde_json::from_value(recorded.result).unwrap();
            saved.round >= 2 && !alerts().await.is_empty() && fleet.held(FIRST) == EARLIER
        })
        .await;
        id
    });
    let converges_before: usize = fleet
        .log()
        .iter()
        .filter(|e| e.starts_with("clis "))
        .count();
    let service_tries_before: usize = fleet
        .log()
        .iter()
        .filter(|e| **e == format!("unable {SERVICES}"))
        .count();
    let first_tries_before: usize = fleet
        .log()
        .iter()
        .filter(|e| **e == format!("unable {FIRST}"))
        .count();
    assert_eq!(first_tries_before, 1);
    fleet.hub(async |s| {
        let recorded = db::operation_step(id, STEP_NO_SENDER)
            .await
            .unwrap()
            .expect("no-sender state persisted");
        let saved: NoSender = serde_json::from_value(recorded.result).unwrap();
        assert!(saved.round >= 2, "{saved:?}");
        assert!(saved.unable.contains(FIRST) && saved.unable.contains(SERVICES));

        operations::resume(s).await.unwrap();
        eventually(
            "another retry on the pinned canary after restart",
            async || {
                let logged = fleet
                    .log()
                    .iter()
                    .filter(|e| **e == format!("unable {SERVICES}"))
                    .count()
                    > service_tries_before;
                if !logged {
                    return false;
                }
                let Some(recorded) = db::operation_step(id, STEP_NO_SENDER).await.unwrap() else {
                    return false;
                };
                let after: NoSender = serde_json::from_value(recorded.result).unwrap();
                after.round > saved.round
            },
        )
        .await;
        let log = fleet.log();
        assert_eq!(
            log.iter().filter(|e| e.starts_with("clis ")).count(),
            converges_before,
            "Hub restart must not rotate or re-converge canaries: {log:?}"
        );
        assert_eq!(
            log.iter()
                .filter(|e| **e == format!("unable {FIRST}"))
                .count(),
            1,
            "Hub restart must not re-try already-unable candidates: {log:?}"
        );
        let after: NoSender = serde_json::from_value(
            db::operation_step(id, STEP_NO_SENDER)
                .await
                .unwrap()
                .unwrap()
                .result,
        )
        .unwrap();
        assert!(after.round > saved.round, "{saved:?} -> {after:?}");
        assert_eq!(alerts().await.len(), 1);

        // Bringing a newly available untried candidate online wakes the rollout immediately.
        fleet.online(s, LAPTOP).await;
        assert_eq!(finished(s, &id.to_string()).await["status"], "succeeded");
        assert!(
            fleet
                .log()
                .iter()
                .any(|e| e == &format!("clis {LAPTOP} {}", now_versions().0)),
            "{:?}",
            fleet.log()
        );
    });
}

#[test]
fn advancing_past_one_probe_resets_unable_for_the_next_probe() {
    let fleet = Fleet::new();
    {
        let mut world = fleet.world.lock().unwrap();
        world.unreleased = vec![model("gpt-9-sol")];
        // `alpha` cannot send `claude` (probe 0) but CAN send `codex` (probe 1);
        // `services` can send `claude` (probe 0) but CANNOT send `codex` (probe 1).
        world.unable_clis.insert((FIRST.into(), "claude".into()));
        world.unable_clis.insert((SERVICES.into(), "codex".into()));
    }
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let done = finished(s, &rollout(s).await.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(alerts().await.is_empty());
        let log = fleet.log();
        assert!(
            log.iter().any(|e| e.starts_with("message claude ")),
            "{log:?}"
        );
        assert!(
            log.iter().any(|e| e == "message codex gpt-9-sol"),
            "{log:?}"
        );
        assert_eq!(log.last().unwrap(), "release gpt-9-sol");
    });
}

/// The order went out and the network went away. The message may have been sent, so it is never sent again.
#[test]
fn a_lost_answer_fails_the_message_even_when_the_machine_is_offline() {
    let fleet = Fleet::new();
    fleet.agent.hold_nth_kind(action::CONN_MESSAGE, 1);
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        fleet.agent.wait_for_held_receipt().await;
        crate::presence::test_go_offline(s, FIRST, Utc::now()).await;
        let runs = fleet.agent.runs();
        let order = runs
            .iter()
            .find(|run| run.kind == action::CONN_MESSAGE)
            .unwrap();
        assert!(s.bus.lose_order_reply(&order.order));
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["error_code"], "provider.message_failed", "{done}");
        assert_eq!(router().await, EARLIER);
        assert_eq!(alerts().await.len(), 1);
        let sent = fleet
            .log()
            .iter()
            .filter(|e| e.starts_with("message"))
            .count();
        assert_eq!(sent, 1);
    });
}

/// A Hub that skipped builds approves other CLIs than the fleet runs, and never recorded what that is.
#[test]
fn an_upgrade_reads_what_the_fleet_ran_before_it_changes_anything() {
    let fleet = Fleet::new();
    {
        let mut world = fleet.world.lock().unwrap();
        world.message = Some(MESSAGE_FAILED);
        world.digest_only = [FIRST, OTHER, SERVICES, LAPTOP].map(Into::into).into();
    }
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        approval::store(&Approval::default()).await.unwrap();
        // These Agents name a digest this Hub cannot read. Nothing goes out until one tells what it holds.
        assert!(!baseline(s).await.unwrap());
        reconcile(s, &mut Retries::new()).await;
        assert!(start(s, Target::core()).await.unwrap().is_none());
        let admitted =
            api::transaction(async || api::converge::admit_node(s, OTHER, None, true).await)
                .await
                .unwrap();
        let converge = admitted.operation.id.to_string();
        admitted.start(s);
        assert_eq!(finished(s, &converge).await["status"], "succeeded");
        assert_eq!(fleet.log(), Vec::<String>::new());

        // Their update brings the set. The canary runs, and its failed message goes back to it.
        fleet.world.lock().unwrap().digest_only.clear();
        for node in [FIRST, OTHER, SERVICES] {
            fleet.online(s, node).await;
        }
        assert!(baseline(s).await.unwrap());
        assert_eq!(approval::load().await.unwrap().clis, Some(earlier()));
        let done = finished(s, &rollout(s).await.to_string()).await;
        assert_eq!(done["error_code"], "provider.message_failed", "{done}");
        assert_eq!(fleet.held(FIRST), EARLIER);
        assert!(!fleet.log().iter().any(|e| e.contains(OTHER)));
    });
}

/// A Hub that skipped the first build with approved sets: no Agent ever got one, and the CLIs come from older pins.
#[test]
fn cli_versions_no_approved_set_names_are_kept_until_a_person_answers() {
    let fleet = Fleet::new();
    let machines = || [FIRST, OTHER, SERVICES, LAPTOP].map(Into::into).into();
    fleet.world.lock().unwrap().silent = machines();
    let nothing_moves = async |s: &TestState| {
        for node in [FIRST, OTHER, SERVICES] {
            fleet.online(s, node).await;
        }
        assert!(!baseline(s).await.unwrap());
        reconcile(s, &mut Retries::new()).await;
        assert!(start(s, Target::core()).await.unwrap().is_none());
        assert_eq!(approval::load().await.unwrap().clis, None);
        assert_eq!(fleet.log(), Vec::<String>::new());
    };
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        approval::store(&Approval::default()).await.unwrap();
        // The old Agents say nothing yet. Their update is on its way, so nobody is asked.
        nothing_moves(s).await;
        assert!(alerts().await.is_empty());

        // The updated ones name versions that are not this Hub's.
        {
            let mut world = fleet.world.lock().unwrap();
            world.silent.clear();
            world.setless = machines();
        }
        nothing_moves(s).await;
        let raised = alerts().await;
        assert_eq!(raised.len(), 1, "{raised:?}");
        assert!(
            raised[0].starts_with("provider_rollout_unknown_baseline")
                && raised[0].contains(&format!("{FIRST} ("))
                && raised[0].contains(&format!("claude {EARLIER}")),
            "{raised:?}"
        );
    });
    fleet.hub(async |s| {
        nothing_moves(s).await;
        assert_eq!(alerts().await.len(), 1, "one alert, also after a restart");

        // A build that names what they run is the baseline.
        for set in fleet.world.lock().unwrap().held.values_mut() {
            *set = ApprovedSet::core();
        }
        for node in [FIRST, OTHER, SERVICES] {
            fleet.online(s, node).await;
        }
        assert!(baseline(s).await.unwrap());
        assert_eq!(
            approval::load().await.unwrap().clis,
            Some(ApprovedSet::core())
        );
    });
}

/// With nothing left to wait for, only the message itself stands between a cancel and the release.
#[test]
fn a_cancel_during_the_message_of_a_new_model_releases_nothing() {
    let fleet = Fleet::new();
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        finished(s, &rollout(s).await.to_string()).await;
        fleet.world.lock().unwrap().unreleased = vec![model("gpt-9-sol")];
        fleet.agent.hold_nth_kind(action::CONN_MESSAGE, 1);
        let id = rollout(s).await;
        fleet.agent.wait_for_held_receipt().await;
        assert!(s.operation_runs.request(id));
        fleet.agent.hold(false);
        s.bus.release_held();
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["status"], "cancelled", "{done}");
        assert!(!fleet.log().iter().any(|e| e.starts_with("release")));
        assert_eq!(fleet.held(OTHER), now_versions().0);
    });
}

/// An account that is connected while the rollout waits brings models nobody sent a message to.
#[test]
fn a_model_that_becomes_available_later_gets_its_own_message_first() {
    let fleet = Fleet::new();
    {
        let mut world = fleet.world.lock().unwrap();
        world.unreleased = vec![model("gpt-9-sol")];
        world.broken.insert((OTHER.into(), now_versions().0));
    }
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        eventually("the wait", async || !alerts().await.is_empty()).await;
        let later = ApprovedModel {
            provider: "grok".into(),
            family: "grok".into(),
            ..model("grok-9")
        };
        {
            let mut world = fleet.world.lock().unwrap();
            world.unreleased.push(later);
            world.broken.clear();
        }
        fleet.online(s, OTHER).await;
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["result"]["models"], json!(["gpt-9-sol"]), "{done}");
        let before = fleet.log().len();
        assert_eq!(fleet.log().last().unwrap(), "release gpt-9-sol");
        assert_eq!(
            finished(s, &rollout(s).await.to_string()).await["status"],
            "succeeded"
        );
        assert_eq!(
            fleet.log()[before..],
            ["message grok grok-9", "release grok-9"]
        );
    });
}

#[test]
fn a_machine_that_failed_blocks_the_models_and_nothing_else() {
    let fleet = Fleet::new();
    {
        let mut world = fleet.world.lock().unwrap();
        world.unreleased = vec![model("gpt-9-sol")];
        world.broken.insert((OTHER.into(), now_versions().0));
    }
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        eventually("the alert", async || !alerts().await.is_empty()).await;
        assert_eq!(fleet.held(SERVICES), now_versions().0);
        let raised = alerts().await;
        assert!(
            raised[0].contains("beta (conn.provider_install_failed)"),
            "{raised:?}"
        );
        assert!(!raised[0].contains(SERVICES) && !raised[0].contains(LAPTOP));
        assert!(!fleet.log().iter().any(|e| e.starts_with("release")));

        // It holds nobody up meanwhile: no node is owned.
        assert!(!s.locks.has_operation(id));
        // Once the machine reports the approved versions, the models follow without a new rollout.
        fleet.world.lock().unwrap().broken.clear();
        fleet.online(s, OTHER).await;
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(fleet.log().last().unwrap(), "release gpt-9-sol");
        assert_eq!(alerts().await.len(), 1);
    });
}

#[test]
fn a_new_model_alone_goes_straight_to_its_message_and_release() {
    let fleet = Fleet::new();
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        finished(s, &rollout(s).await.to_string()).await;
        let before = fleet.log().len();
        fleet.world.lock().unwrap().unreleased = vec![model("gpt-9-sol")];
        let done = finished(s, &rollout(s).await.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            fleet.log()[before..],
            ["message codex gpt-9-sol", "release gpt-9-sol"]
        );
    });
}

/// Cancels the rollout while the `nth` order of `kind` is out, and returns what happened.
fn cancelled(kind: &'static str, nth: usize) -> Fleet {
    let fleet = Fleet::new();
    fleet.world.lock().unwrap().unreleased = vec![model("gpt-9-sol")];
    fleet.agent.hold_nth_kind(kind, nth);
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        let id = rollout(s).await;
        fleet.agent.wait_for_held_receipt().await;
        assert!(s.operation_runs.request(id));
        // The machine still works on the order, whatever it reported before. Going back waits for its end.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            db::get_operation(id)
                .await
                .unwrap()
                .unwrap()
                .status
                .is_open()
        );
        fleet.agent.hold(false);
        s.bus.release_held();
        let done = finished(s, &id.to_string()).await;
        assert_eq!(done["status"], "cancelled", "{kind} {nth}: {done}");
        assert_eq!(router().await, EARLIER);
        let approval = approval::load().await.unwrap();
        assert_eq!(approval.clis, Some(earlier()));
        assert_eq!((approval.first, approval.previous), (None, None));
        // A person decided, so nobody is called, and the Hub does not start over.
        assert!(alerts().await.is_empty());
        assert!(start(s, Target::core()).await.unwrap().is_none());
    });
    fleet
}

#[test]
fn a_cancel_leaves_every_machine_on_the_previous_set() {
    for (kind, nth) in [
        (action::TOOL_UPDATE, 1),
        (action::NODE_CONVERGE, 1),
        (action::CONN_MESSAGE, 1),
        (action::NODE_CONVERGE, 2),
    ] {
        let fleet = cancelled(kind, nth);
        for node in [FIRST, OTHER, SERVICES, LAPTOP] {
            assert_eq!(fleet.held(node), EARLIER, "{kind} {nth} {node}");
        }
        assert!(!fleet.log().iter().any(|e| e.starts_with("release")));
    }
}

/// The Hub restarts into a merge that approves other versions while its rollout is under way.
#[test]
fn a_newer_merge_replaces_an_open_rollout_with_one_set() {
    for (passes, kind, nth) in [
        (true, action::CONN_MESSAGE, 1),
        (false, action::CONN_MESSAGE, 1),
        (true, action::NODE_CONVERGE, 2),
        (false, action::NODE_CONVERGE, 2),
    ] {
        let fleet = Fleet::new();
        let mut replaced = Target::core();
        replaced.clis.claude.version = "0.0.2".into();
        replaced.ai_router.version = "0.0.2".into();
        replaced.ai_router.url = orbit_core_yaml::approved::ai_router_url("0.0.2");
        fleet.agent.hold_nth_kind(kind, nth);
        let old = fleet.hub(async |s| {
            fleet.enroll(s).await;
            let id = start(s, replaced.clone()).await.unwrap().unwrap().id;
            fleet.agent.wait_for_held_receipt().await;
            id
        });
        fleet.agent.hold(false);
        fleet.agent.drain_pending();
        fleet.world.lock().unwrap().message = (!passes).then_some(MESSAGE_FAILED);
        // Versions whose messages never came back are not what a stop goes back to.
        let proven = kind == action::NODE_CONVERGE;
        fleet.hub(async |s| {
            operations::resume(s).await.unwrap();
            let done = finished(s, &old.to_string()).await;
            assert_eq!(done["status"], "cancelled", "{done}");
            let done = finished(s, &rollout(s).await.to_string()).await;
            let (clis, version) = match (passes, proven) {
                (true, _) => now_versions(),
                (false, true) => ("0.0.2".into(), "0.0.2".into()),
                (false, false) => (EARLIER.into(), EARLIER.into()),
            };
            let status = if passes { "succeeded" } else { "failed" };
            assert_eq!(done["status"], status, "{kind} {passes}: {done}");
            assert_eq!(router().await, version);
            for node in [FIRST, OTHER, SERVICES] {
                assert_eq!(fleet.held(node), clis, "{kind} {passes} {node}");
            }
            let approval = approval::load().await.unwrap();
            assert_eq!(approval.clis.unwrap().claude.version, clis);
            assert_eq!((approval.first, approval.previous), (None, None));
        });
    }
}

/// A rollout that waits for a machine keeps no node, and a Hub release starts beside it.
#[test]
fn a_rollout_without_a_first_machine_waits_and_holds_nothing() {
    let fleet = Fleet::new();
    fleet.hub(async |s| {
        fleet.enroll(s).await;
        db::sql("DELETE FROM conn_node_environments")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let id = rollout(s).await;
        eventually("the router", async || router().await == now_versions().1).await;
        assert!(!s.locks.has_operation(id));
        assert!(!db::has_running_node_operation(OTHER).await.unwrap());
        for node in [FIRST, OTHER, SERVICES] {
            assert_eq!(fleet.held(node), EARLIER);
        }
        db::conn::upsert_node_env(
            FIRST,
            "env-alpha",
            FIRST,
            "https://conn.test",
            "sealed",
            None,
            None,
            Utc::now(),
        )
        .await
        .unwrap();
        assert_eq!(finished(s, &id.to_string()).await["status"], "succeeded");
    });
}

mod keeping_machines_on_their_set {
    use super::*;

    fn observed(node: &str, report: &Report) -> Value {
        json!({
            "node": node,
            "observed_at": Utc::now(),
            "roles": if node == "dev" {
                json!({"app-dev": {"planned": "p", "applied": "p", "drift": []}})
            } else {
                json!({})
            },
            "tools": {},
            "settings": "s",
            "role_settings": orbit_proto::RoleSettings::default().digest(),
            "provider_clis": report,
        })
    }

    /// Takes the approved set. The Linux node fails to install it.
    fn with_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new_with_node(|node, kind, params| {
                if kind != action::NODE_CONVERGE {
                    return Ok(json!({"applied": true}));
                }
                let set: ApprovedSet =
                    serde_json::from_value(params["provider_clis"].clone()).unwrap();
                let failed = node == "dev";
                let report = Report {
                    approved: Some(set.digest()),
                    held: None,
                    active: if failed {
                        Default::default()
                    } else {
                        set.versions()
                    },
                    failed: failed.then(|| INSTALL_FAILED.to_owned()),
                    host: (!failed).then_some(HostUse::Managed),
                };
                let roles = if failed {
                    json!({"app-dev": {"status": "converged"}})
                } else {
                    json!({})
                };
                Ok(json!({"roles": roles, "state": observed(node, &report)}))
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    async fn machine(state: &TestState, name: &str, platform: &str, report: Option<Report>) {
        db::insert_node(name, "10.0.0.5", &[], Utc::now())
            .await
            .unwrap();
        db::sql("UPDATE nodes SET platform = ?1 WHERE name = ?2")
            .unwrap()
            .bind(platform)
            .bind(name)
            .update()
            .await
            .unwrap();
        let key = state.bus.agent().unwrap().seal_key(name);
        db::record_seal_key(name, &key).await.unwrap();
        crate::presence::test_heartbeat(name, Utc::now())
            .await
            .unwrap();
        let mut report = observed(name, &report.clone().unwrap_or_default());
        if name == "old" {
            report.as_object_mut().unwrap().remove("provider_clis");
        }
        let report: NodeState = serde_json::from_value(report).unwrap();
        state.node_states.record(report, Utc::now());
    }

    #[laravel::test(app = with_agent)]
    async fn machines_holding_another_set_get_the_approved_one_and_failures_back_off(
        app: Application,
    ) {
        let state = state(&app).await;
        let mut earlier = ApprovedSet::core().without_linux_arm64();
        earlier.claude.version = "0.0.1".into();
        let earlier = Report {
            approved: Some(earlier.digest()),
            held: None,
            active: earlier.versions(),
            failed: None,
            host: None,
        };
        let hosting = Report {
            host: Some(HostUse::Managed),
            ..earlier.clone()
        };
        // A Mac without a Remote Control setting, a Linux app node, a Linux machine without roles whose own Conn
        // service lives outside the Conn Server release tree, and an Agent from before the approved set.
        machine(&state, "mac", "macos", Some(hosting.clone())).await;
        machine(&state, "solo", "linux", Some(hosting)).await;
        machine(&state, "dev", "linux", Some(earlier)).await;
        machine(&state, "old", "linux", None).await;
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();

        let mut retries = Retries::new();
        let now = Utc::now();
        let mut started = machines(&state, &mut retries, now).await.unwrap();
        started.sort();
        let names: Vec<_> = started.iter().map(|(node, _)| node.as_str()).collect();
        assert_eq!(names, ["dev", "mac", "solo"]);
        for (_, id) in &started {
            let done = finished(&state, &id.to_string()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
        }
        let orders = state.bus.agent().unwrap().runs();
        let order = |node: &str| {
            orders
                .iter()
                .find(|run| run.node == node && run.kind == action::NODE_CONVERGE)
                .unwrap()
                .params
                .clone()
        };
        assert_eq!(order("dev")["roles"], json!(["app-dev"]));
        // The Mac's order carries the set alone, never settings nobody made.
        assert_eq!(order("mac")["roles"], json!([]));
        assert!(order("mac").get("settings").is_none());
        assert_eq!(order("solo")["roles"], json!([]));
        assert_eq!(order("solo")["provider_cli"], true);

        // The Mac and the standalone service hold the set now. The failed node waits before its next order.
        assert_eq!(machines(&state, &mut retries, now).await.unwrap(), []);
        let later = now + TimeDelta::seconds(RETRY_INITIAL_SECS);
        let again = machines(&state, &mut retries, later).await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].0, "dev");
        finished(&state, &again[0].1.to_string()).await;
        assert_eq!(machines(&state, &mut retries, later).await.unwrap(), []);
    }
}
