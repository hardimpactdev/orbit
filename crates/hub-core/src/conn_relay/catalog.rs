//! Replay the AI Router's public model catalog when a Conn Server becomes reachable.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::StreamExt as _;
use orbit_proto::rpc::{ModelCatalog, ModelCatalogDeliver};
use tokio::sync::{broadcast, watch};

use crate::{AppState, bus::Callee, db};

#[derive(Clone)]
enum Scope {
    All,
    Node(String),
    Host(String),
    Instance(i64, Option<String>),
}

/// Readiness is an edge. With no collector, the next one replays to everyone.
#[derive(Clone)]
pub struct Readiness {
    events: broadcast::Sender<Scope>,
    // Retry an unacknowledged host delivery on its next healthy report.
    hosts: Arc<Mutex<HashMap<String, HostDelivery>>>,
}

#[derive(Default)]
struct HostDelivery {
    revision: u64,
    generation: u64,
    retry: bool,
}

impl Default for Readiness {
    fn default() -> Self {
        Self {
            events: broadcast::channel(256).0,
            hosts: Default::default(),
        }
    }
}

fn ready_host(conn_server: &orbit_proto::conn_server::ConnServerObservation) -> Option<&str> {
    let host = conn_server.host.as_ref()?;
    if host.healthy && host.outcome == orbit_proto::conn_server::HostConnServerOutcome::Ready {
        host.active.as_deref()
    } else {
        None
    }
}

impl Readiness {
    // The collector spawns independent deliveries. A delayed task can start
    // after a newer publication, or finish after a replay to a replacement.
    fn begin_host(&self, node: &str, revision: u64) -> Option<u64> {
        let mut hosts = self.hosts.lock().expect("catalog deliveries");
        let delivery = hosts.entry(node.to_owned()).or_default();
        if revision < delivery.revision {
            return None;
        }
        delivery.revision = revision;
        delivery.generation += 1;
        delivery.retry = false;
        Some(delivery.generation)
    }

    fn finish_host(&self, node: &str, generation: u64, acknowledged: bool) {
        let mut hosts = self.hosts.lock().expect("catalog deliveries");
        if let Some(delivery) = hosts.get_mut(node)
            && delivery.generation == generation
        {
            delivery.retry = !acknowledged;
        }
    }

    /// Keeps under `new` what the host called `old` was sent.
    pub(crate) fn rename(&self, old: &str, new: &str) {
        let mut hosts = self.hosts.lock().expect("catalog deliveries");
        hosts.remove(new);
        if let Some(delivery) = hosts.remove(old) {
            hosts.insert(new.to_owned(), delivery);
        }
    }

    // Include resolution in the delivery generation. A missing owner or key,
    // a failed query and a negative reply all leave the same work pending.
    async fn deliver_host(
        &self,
        node: &str,
        revision: u64,
        attempt: impl Future<Output = db::Result<bool>>,
    ) -> db::Result<()> {
        let Some(generation) = self.begin_host(node, revision) else {
            return Ok(());
        };
        let result = attempt.await;
        self.finish_host(node, generation, matches!(result, Ok(true)));
        result.map(|_| ())
    }

    // A delivery to everyone stands in for the readiness of these hosts. Each stays pending unless the delivery gets
    // as far as its own attempt for the host, which then decides.
    async fn absorbing(
        &self,
        hosts: &[String],
        revision: u64,
        delivery: impl Future<Output = db::Result<()>>,
    ) -> db::Result<()> {
        let begun: Vec<_> = hosts
            .iter()
            .filter_map(|node| Some((node, self.begin_host(node, revision)?)))
            .collect();
        let result = delivery.await;
        for (node, generation) in begun {
            self.finish_host(node, generation, false);
        }
        result
    }

    pub(crate) fn node(&self, node: &str) {
        let _ = self.events.send(Scope::Node(node.to_owned()));
    }

    /// Reconcile a Conn Server upgrade or a VM link opening even if power stayed awake.
    /// A report can only trigger delivery on the reporting node.
    pub(crate) fn reported(
        &self,
        before: Option<&orbit_proto::state::NodeState>,
        now: &orbit_proto::state::NodeState,
    ) {
        use orbit_proto::conn_server::InstanceConnServerState;

        let guest = |id: u64| {
            if let Ok(id) = i64::try_from(id) {
                let _ = self
                    .events
                    .send(Scope::Instance(id, Some(now.node.clone())));
            }
        };
        if let Some(conn_server) = &now.conn_server_observation {
            let previous = before.and_then(|report| report.conn_server_observation.as_ref());
            if let Some(active) = ready_host(conn_server)
                && (self
                    .hosts
                    .lock()
                    .expect("catalog deliveries")
                    .get(&now.node)
                    .is_some_and(|d| d.retry)
                    || previous.and_then(ready_host) != Some(active))
            {
                self.host(&now.node);
            }
            for (&id, server) in &conn_server.instances {
                if server.state == InstanceConnServerState::Current
                    && previous.and_then(|old| old.instances.get(&id)) != Some(server)
                {
                    guest(id);
                }
            }
        }
        for (&id, vm) in &now.vm_observations {
            if vm.running
                && !before
                    .and_then(|old| old.vm_observations.get(&id))
                    .is_some_and(|old| old.running)
            {
                guest(id);
            }
        }
    }

    /// The host registration has committed, including a re-registration of the same server.
    pub fn host(&self, node: &str) {
        let _ = self.events.send(Scope::Host(node.to_owned()));
    }

    /// A create or wake may still be inside a transaction. Never relay before it commits.
    pub async fn instance(&self, id: i64) {
        let ready = self.events.clone();
        if laravel::db::after_commit(move || async move {
            let _ = ready.send(Scope::Instance(id, None));
            Ok(())
        })
        .await
        .is_err()
        {
            tracing::warn!(instance = id, "could not schedule model catalog replay");
        }
    }
}

/// Runs for the lifetime of the configured AI Router collector, which pushes each stored catalog into `catalogs`. It
/// starts with the one that is there, and replays when the Hub is back at NATS, where deliveries of a change can have
/// failed.
pub async fn follow(catalogs: watch::Receiver<Option<ModelCatalog>>) {
    let Ok(state) = laravel::resolve::<AppState>().await else {
        tracing::warn!("model catalog relay has no Hub state");
        return;
    };
    serve(&state, catalogs).await;
}

async fn serve(state: &AppState, mut catalogs: watch::Receiver<Option<ModelCatalog>>) {
    let mut ready = state.catalog_ready.events.subscribe();
    let mut connection = state.nats_connection.subscribe();
    let mut current: Option<Arc<ModelCatalog>> = None;
    catalogs.mark_changed();
    loop {
        let mut scope = tokio::select! {
            changed = catalogs.changed() => {
                if changed.is_err() {
                    return;
                }
                None
            }
            changed = connection.changed() => {
                if changed.is_err() {
                    return;
                }
                let (_, connected) = *connection.borrow_and_update();
                connected.then_some(Scope::All)
            }
            event = ready.recv() => match event {
                Ok(scope) => Some(scope),
                Err(broadcast::error::RecvError::Lagged(_)) => Some(Scope::All),
                Err(broadcast::error::RecvError::Closed) => return,
            }
        };
        let mut absorbed = Vec::new();
        // Any branch can win while a catalog change is waiting. Take the change first, so that nothing replays a
        // destroyed or replaced catalog.
        match catalogs.borrow_and_update().as_ref() {
            None => current = None,
            Some(catalog)
                if current
                    .as_ref()
                    .is_none_or(|last| catalog.revision > last.revision) =>
            {
                current = Some(Arc::new(catalog.clone()));
                if let Some(Scope::Host(node)) = scope.replace(Scope::All) {
                    absorbed.push(node);
                }
            }
            Some(_) => {}
        }
        let (Some(scope), Some(catalog)) = (scope, current.as_ref()) else {
            continue;
        };
        if matches!(scope, Scope::All) {
            // This delivery looks up every destination after this point, so it covers the readiness already queued.
            loop {
                match ready.try_recv() {
                    Ok(Scope::Host(node)) => absorbed.push(node),
                    Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
        let catalog = Arc::clone(catalog);
        let state = state.clone();
        laravel::task::spawn(async move {
            let attempt = deliver(&state, scope, &catalog);
            let delivered = state
                .catalog_ready
                .absorbing(&absorbed, catalog.revision, attempt);
            if delivered.await.is_err() {
                tracing::warn!("could not read model catalog destinations");
            }
        });
    }
}

async fn destinations(scope: &Scope) -> db::Result<Vec<laravel::db::Row>> {
    // Host registrations live outside extension inventory. Never load their admin sessions.
    let (node, instance, host_only) = match scope {
        Scope::All => (None, None, false),
        Scope::Node(node) => (Some(node.as_str()), None, false),
        Scope::Host(node) => (Some(node.as_str()), None, true),
        Scope::Instance(id, owner) => (owner.as_deref(), Some(*id), false),
    };
    db::sql(
        "SELECT (SELECT name FROM nodes WHERE id = node), environment_id, NULL FROM conn_node_environments h
         WHERE (?1 IS NULL OR node = (SELECT id FROM nodes WHERE name = ?1)) AND ?2 IS NULL
           AND NOT EXISTS (SELECT 1 FROM conn_environments WHERE environment_id = h.environment_id)
         UNION ALL
         SELECT COALESCE((SELECT name FROM node_names WHERE id = e.node), e.node), e.environment_id, e.instance_id FROM conn_environments e
         JOIN instances i ON i.id = e.instance_id AND i.node = e.node
         WHERE i.status = 'active' AND i.power = 'awake' AND i.kind != 'production'
           AND e.environment_id IS NOT NULL AND (?1 IS NULL OR e.node = (SELECT id FROM nodes WHERE name = ?1))
           AND NOT EXISTS (SELECT 1 FROM conn_node_environments WHERE environment_id = e.environment_id)
           AND (?2 IS NULL OR e.instance_id = ?2) AND NOT ?3",
    )?
    .bind(node)
    .bind(instance)
    .bind(host_only)
    .select()
    .await
}

async fn deliver(state: &AppState, scope: Scope, catalog: &ModelCatalog) -> db::Result<()> {
    if let Scope::Host(name) = &scope {
        return state
            .catalog_ready
            .deliver_host(name, catalog.revision, async {
                // The host registration is unique by node.
                let rows = destinations(&scope).await?;
                let Some(row) = rows.first() else {
                    return Ok(false);
                };
                send_one(state, name, None, row, catalog).await
            })
            .await;
    }

    futures::stream::iter(destinations(&scope).await?)
        .for_each_concurrent(16, |row| async move {
            let send = async {
                let name: String = row.try_get(0)?;
                let instance = row
                    .try_get::<Option<i64>>(2)?
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| laravel::Error::msg("invalid Instance ID"))?;
                let attempt = send_one(state, &name, instance, &row, catalog);
                if instance.is_none() {
                    state
                        .catalog_ready
                        .deliver_host(&name, catalog.revision, attempt)
                        .await
                } else {
                    attempt.await.map(|_| ())
                }
            };
            if send.await.is_err() {
                tracing::warn!("could not resolve model catalog owner");
            }
        })
        .await;
    Ok(())
}

async fn send_one(
    state: &AppState,
    node: &str,
    instance_id: Option<u64>,
    row: &laravel::db::Row,
    catalog: &ModelCatalog,
) -> db::Result<bool> {
    let environment_id: String = row.try_get(1)?;
    if !state.presence.is_online(node)
        || environment_id.trim().is_empty()
        || db::conn::serving_node(&environment_id).await?.as_deref() != Some(node)
    {
        return Ok(false);
    }
    let Some(callee) = Callee::find(state, node).await? else {
        return Ok(false);
    };
    let call = ModelCatalogDeliver {
        instance_id,
        environment_id,
        catalog: catalog.clone(),
    };
    let retry = crate::operations::call_retry_window(state, node).await?;
    let answer = callee
        .call(state, &call, super::PROMPT_TIMEOUT, retry)
        .await;
    // A peer can return arbitrary error text. Only acknowledge the requested revision.
    let acknowledged = answer.is_ok_and(|ack| ack.revision == catalog.revision);
    if !acknowledged {
        tracing::warn!(%node, instance_id, revision = catalog.revision, "model catalog not acknowledged");
    }
    Ok(acknowledged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bus::{Bus, fake::Agent},
        presence, testing,
    };
    use chrono::Utc;
    use orbit_proto::rpc::kind;
    use serde_json::{Value, json};
    use tokio::sync::mpsc;

    const CONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.CONNECT";
    const DISCONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.DISCONNECT";

    fn fixture(case: &str) -> Value {
        let cases: Value =
            serde_json::from_str(include_str!("../../../../contracts/ai-router-models.json"))
                .unwrap();
        cases[case]["answer"]["catalog"].clone()
    }

    async fn node(state: &AppState, name: &str, address: &str) {
        db::insert_node(name, address, &[], Utc::now())
            .await
            .unwrap();
        db::set_nats_key(name, &format!("U{name}")).await.unwrap();
        // Its reports below name it as the agents from before the identities do.
        db::node_wire::test_legacy(name, None).await;
        db::record_seal_key(name, &state.bus.agent().unwrap().seal_key(name))
            .await
            .unwrap();
    }

    async fn host(node: &str, env: &str) {
        db::conn::upsert_node_env(
            node,
            env,
            "host",
            "https://host.test",
            "synthetic-admin",
            None,
            None,
            Utc::now(),
        )
        .await
        .unwrap();
    }

    async fn guest(node: &str, env: &str) -> i64 {
        let id = testing::instance_on(node, env, "generic", "active").await;
        db::conn::reserve(id, node, "guest.test", (8000, 8010), Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::conn::set_environment_id(id, env, Utc::now())
            .await
            .unwrap();
        id
    }

    fn hub(agent: Arc<Agent>) -> laravel::Application {
        testing::builder(move |state| {
            state.bus = Bus::new(state.nats.clone(), &state.subject_prefix)
                .with_agent(Arc::clone(&agent))
                .into();
        })
        .create()
    }

    #[tokio::test]
    async fn model_family_relay_targets_only_awake_owners_and_isolates_failed_peers() {
        let agent = Agent::new(|kind, params| {
            assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
            assert_eq!(params["catalog"], fixture("list"));
            assert!(!params.to_string().contains("synthetic-admin"));
            match params["environment_id"].as_str().unwrap() {
                "older" => Err(orbit_proto::ActionError::coded(
                    "rpc.unsupported",
                    "synthetic-private",
                )),
                "unavailable" => Err(orbit_proto::ActionError::coded(
                    "conn.unavailable",
                    "synthetic-private",
                )),
                "linux" => Ok(json!({"revision":6,"applied":true})),
                "mac" => Ok(json!({"revision":7,"applied":false})),
                _ => panic!("sent to an ineligible environment"),
            }
        });
        let app = hub(Arc::clone(&agent));
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            node(&state, "n1", "192.0.2.1").await;
            node(&state, "n2", "192.0.2.2").await;
            node(&state, "n3", "192.0.2.3").await;
            for name in ["n1", "n2"] {
                state
                    .presence
                    .test_put(presence::test_beat(name), Utc::now());
            }
            host("n1", "older").await;
            host("n2", "unavailable").await;
            guest("n3", "offline").await;
            let linux = guest("n1", "linux").await;
            let mac = guest("n2", "mac").await;
            db::instances::set_vm_template(mac, "studio-vm")
                .await
                .unwrap();
            let asleep = guest("n2", "parked").await;
            db::instances::set_power(asleep, "asleep", Utc::now())
                .await
                .unwrap();
            let wrong = guest("n1", "foreign").await;
            db::sql("UPDATE conn_environments SET node=(SELECT id FROM nodes WHERE name = 'n2'), port=9000 WHERE instance_id=?1")
                .unwrap()
                .bind(wrong)
                .update()
                .await
                .unwrap();

            // The two registration tables cannot enforce uniqueness across each other.
            host("n3", "ambiguous").await;
            guest("n1", "ambiguous").await;
            let catalog = serde_json::from_value(fixture("list")).unwrap();
            deliver(&state, Scope::All, &catalog).await.unwrap();
            let targets = || {
                let mut runs = agent
                    .runs()
                    .into_iter()
                    .map(|run| {
                        (
                            run.node,
                            run.params["environment_id"].as_str().unwrap().to_owned(),
                            run.params["instance_id"].as_i64(),
                        )
                    })
                    .collect::<Vec<_>>();
                runs.sort();
                runs
            };
            assert_eq!(
                targets(),
                [
                    ("n1".into(), "linux".into(), Some(linux)),
                    ("n1".into(), "older".into(), None),
                    ("n2".into(), "mac".into(), Some(mac)),
                    ("n2".into(), "unavailable".into(), None),
                ]
            );
            deliver(&state, Scope::Instance(linux, Some("n2".into())), &catalog)
                .await
                .unwrap();
            deliver(&state, Scope::Instance(asleep, None), &catalog)
                .await
                .unwrap();
            assert_eq!(agent.runs().len(), 4);
            deliver(&state, Scope::Host("n1".into()), &catalog)
                .await
                .unwrap();
            assert_eq!(agent.runs().len(), 5);
            assert_eq!(agent.runs()[4].params["environment_id"], "older");
        })
        .await;
    }

    async fn advisory(state: &AppState, subject: &str, id: u64) {
        let payload =
            json!({"server":{"id":"S1"},"client":{"id":id,"user":"Un1","name":"orbit-agent n1"}});
        presence::apply_advisory(
            state,
            subject,
            &serde_json::to_vec(&payload).unwrap(),
            presence::DISCONNECT_GRACE,
        )
        .await;
    }

    #[test]
    fn model_family_relay_replays_only_on_conn_server_and_vm_readiness_changes() {
        use orbit_proto::{state::NodeState, vm_link::VmObservation};

        let ready = Readiness::default();
        let mut events = ready.events.subscribe();
        let mut report: NodeState = serde_json::from_value(json!({
            "node":"mac", "observed_at":Utc::now(), "roles":{}, "tools":{}, "settings":"",
            "conn_server_observation":{"install":"current","host":{"active":"release-1","healthy":true,"outcome":"ready"}},
            "vm_observations":{"7":VmObservation::stopped()}
        }))
        .unwrap();
        ready.reported(None, &report);
        assert!(matches!(events.try_recv(), Ok(Scope::Host(node)) if node == "mac"));
        let before = report.clone();
        report.vm_observations.insert(7, VmObservation::opened());
        ready.reported(Some(&before), &report);
        assert!(matches!(events.try_recv(), Ok(Scope::Instance(7, Some(node))) if node == "mac"));
        let before = report.clone();
        report
            .conn_server_observation
            .as_mut()
            .unwrap()
            .host
            .as_mut()
            .unwrap()
            .active = Some("release-2".into());
        ready.reported(Some(&before), &report);
        assert!(matches!(events.try_recv(), Ok(Scope::Host(node)) if node == "mac"));
        ready.reported(Some(&report), &report);
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn host_conn_server_replay_first_registration_after_ready_delivers_once() {
        let agent = Agent::new(|kind, params| {
            assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
            assert_eq!(params["environment_id"], "fixture");
            assert!(params["instance_id"].is_null());
            assert_eq!(params["catalog"], fixture("list"));
            assert!(!params.to_string().contains("synthetic-admin"));
            Ok(json!({"revision":7,"applied":true}))
        });
        let app = hub(agent.clone());
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            let name = "conn-server-four";
            node(&state, name, "192.0.2.10").await;
            state
                .presence
                .test_put(presence::test_beat(name), Utc::now());
            let catalog = serde_json::from_value(fixture("list")).unwrap();
            let ready = &state.catalog_ready;
            let mut events = ready.events.subscribe();
            let report = serde_json::from_value(json!({
                "node":name,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"missing",
                    "host":{"active":"replacement","healthy":true,"outcome":"ready"}}
            }))
            .unwrap();

            assert!(db::conn::node_env(name).await.unwrap().is_none());
            ready.reported(None, &report);
            deliver(&state, events.try_recv().unwrap(), &catalog)
                .await
                .unwrap();
            assert!(agent.runs().is_empty());

            // Registration commits after the replacement's readiness report.
            // No new catalog publication or change of release is needed.
            let saved = db::conn::upsert_node_env(
                name,
                "fixture",
                "Test Conn Server",
                "http://192.0.2.10:3774",
                "synthetic-admin",
                None,
                None,
                Utc::now(),
            )
            .await
            .unwrap();
            ready.host(&saved.node);
            deliver(&state, events.try_recv().unwrap(), &catalog)
                .await
                .unwrap();
            assert_eq!(agent.runs().len(), 1);
            ready.reported(Some(&report), &report);
            assert!(events.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn host_conn_server_replay_unchanged_report_recovers_lookup_failures() {
        let agent = Agent::new(|kind, params| {
            assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
            assert!(!params.to_string().contains("synthetic-admin"));
            Ok(json!({"revision":7,"applied":true}))
        });
        let app = hub(agent.clone());
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            let name = "conn-server-three";
            node(&state, name, "192.0.2.12").await;
            host(name, "env-three").await;
            state
                .presence
                .test_put(presence::test_beat(name), Utc::now());
            let catalog = serde_json::from_value(fixture("list")).unwrap();
            let ready = &state.catalog_ready;
            let mut events = ready.events.subscribe();
            let report = serde_json::from_value(json!({
                "node":name,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"missing",
                    "host":{"active":"replacement","healthy":true,"outcome":"ready"}}
            }))
            .unwrap();

            ready.reported(None, &report);
            db::sql("ALTER TABLE conn_node_environments RENAME TO unavailable")
                .unwrap()
                .statement()
                .await
                .unwrap();
            assert!(
                deliver(&state, events.try_recv().unwrap(), &catalog)
                    .await
                    .is_err()
            );
            db::sql("ALTER TABLE unavailable RENAME TO conn_node_environments")
                .unwrap()
                .statement()
                .await
                .unwrap();
            db::sql("UPDATE nodes SET seal_key = NULL WHERE name = ?1")
                .unwrap()
                .bind(name)
                .update()
                .await
                .unwrap();
            ready.reported(Some(&report), &report);
            deliver(&state, events.try_recv().unwrap(), &catalog)
                .await
                .unwrap();
            assert!(agent.runs().is_empty());

            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            ready.reported(Some(&report), &report);
            deliver(&state, events.try_recv().unwrap(), &catalog)
                .await
                .unwrap();
            assert_eq!(agent.runs().len(), 1);
            ready.reported(Some(&report), &report);
            assert!(events.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn host_conn_server_replay_late_ack_cannot_cancel_a_newer_retry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| {
            assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
            assert_eq!(params["catalog"]["revision"], 8);
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => Err(orbit_proto::ActionError::coded(
                    "conn.unavailable",
                    "synthetic-private",
                )),
                1 => Ok(json!({"revision":8,"applied":true})),
                _ => panic!("duplicate replay after latest acknowledgement"),
            }
        });
        let app = hub(agent.clone());
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            let name = "conn-server-two";
            node(&state, name, "192.0.2.11").await;
            host(name, "env-two").await;
            state
                .presence
                .test_put(presence::test_beat(name), Utc::now());
            let ready = &state.catalog_ready;
            let mut events = ready.events.subscribe();
            let report = serde_json::from_value(json!({
                "node":name,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"missing",
                    "host":{"active":"replacement","healthy":true,"outcome":"ready"}}
            }))
            .unwrap();
            let mut catalog: ModelCatalog = serde_json::from_value(fixture("list")).unwrap();
            let older = ready.begin_host(name, catalog.revision).unwrap();
            catalog.revision = 8;
            deliver(&state, Scope::All, &catalog).await.unwrap();
            ready.finish_host(name, older, true);
            assert!(ready.begin_host(name, 7).is_none());
            ready.reported(Some(&report), &report);
            let retry = events.try_recv().unwrap();
            assert!(matches!(&retry, Scope::Host(n) if n == name));
            // The same catalog can also be in flight to a previous host process.
            let previous = ready.begin_host(name, 8).unwrap();
            deliver(&state, retry, &catalog).await.unwrap();
            ready.finish_host(name, previous, false);
            ready.reported(Some(&report), &report);
            assert!(events.is_empty());
            assert_eq!(agent.runs().len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn host_conn_server_replay_waits_for_readiness_and_retries_until_acknowledged() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let count = AtomicUsize::new(0);
        let agent = Agent::new(move |kind, params| {
            assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
            assert_eq!(params["catalog"], fixture("list"));
            assert!(params["instance_id"].is_null());
            assert!(!params.to_string().contains("synthetic-admin"));
            match count.fetch_add(1, Ordering::SeqCst) {
                0 => Err(orbit_proto::ActionError::coded(
                    "rpc.unsupported",
                    "synthetic-private",
                )),
                1 => Err(orbit_proto::ActionError::coded(
                    "conn.unavailable",
                    "synthetic-private",
                )),
                2 => Ok(json!({"revision":6,"applied":true})),
                3 => Ok(json!({"revision":7,"applied":false})),
                _ => panic!("duplicate replay"),
            }
        });
        let app = hub(agent.clone());
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            node(&state, "conn-server-one", "192.0.2.10").await;
            host("conn-server-one", "env-one").await;
            state
                .presence
                .test_put(presence::test_beat("conn-server-one"), Utc::now());
            let catalog = serde_json::from_value(fixture("list")).unwrap();
            let ready = &state.catalog_ready;
            let mut events = ready.events.subscribe();
            let report = |active: &str, healthy: bool| {
                serde_json::from_value(json!({
                "node":"conn-server-one","observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"current","active":"instance-only",
                    "host":{"active":active,"healthy":healthy,"outcome":"ready"}}
            })).unwrap()
            };
            let old = report("0.7.7", true);
            let starting = report("replacement", false);
            let new = report("replacement", true);
            deliver(&state, Scope::All, &catalog).await.unwrap();
            ready.reported(Some(&old), &starting);
            assert!(events.is_empty());
            for previous in [&starting, &new, &new] {
                ready.reported(Some(previous), &new);
                let scope = events.try_recv().unwrap();
                assert!(matches!(&scope, Scope::Host(n) if n == "conn-server-one"));
                deliver(&state, scope, &catalog).await.unwrap();
            }
            ready.reported(Some(&new), &new);
            assert!(events.is_empty());
            assert_eq!(agent.runs().len(), 4);
        })
        .await;
    }

    #[tokio::test]
    async fn model_family_relay_old_receiver_gets_new_catalog_fields_after_its_update() {
        use std::sync::{
            Mutex as StdMutex,
            atomic::{AtomicBool, Ordering},
        };
        // The pre-change reader's model fields. Anything else is refused.
        const OLD: [&str; 6] = [
            "provider",
            "id",
            "display_name",
            "family",
            "version",
            "legacy",
        ];
        let agent_updated = Arc::new(AtomicBool::new(false));
        let conn_server_updated = Arc::new(AtomicBool::new(false));
        let applied = Arc::new(StdMutex::new(Vec::<String>::new()));
        let agent = Agent::new({
            let (agent_updated, conn_server_updated, applied) = (
                Arc::clone(&agent_updated),
                Arc::clone(&conn_server_updated),
                Arc::clone(&applied),
            );
            move |kind, params| {
                assert_eq!(kind, kind::MODEL_CATALOG_DELIVER);
                assert_eq!(params["catalog"], fixture("list"));
                let new_fields = params["catalog"]["models"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| {
                        m.as_object()
                            .unwrap()
                            .keys()
                            .any(|k| !OLD.contains(&k.as_str()))
                    });
                assert!(new_fields);
                let env = params["environment_id"].as_str().unwrap();
                if !agent_updated.load(Ordering::SeqCst) {
                    return Err(orbit_proto::ActionError::coded(
                        "rpc.request_invalid",
                        "synthetic-private",
                    ));
                }
                if env == "env-host" && !conn_server_updated.load(Ordering::SeqCst) {
                    return Err(orbit_proto::ActionError::coded(
                        "conn.unavailable",
                        "synthetic-private",
                    ));
                }
                applied.lock().unwrap().push(env.to_owned());
                Ok(json!({"revision":7,"applied":true}))
            }
        });
        let app = hub(Arc::clone(&agent));
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            node(&state, "n1", "192.0.2.1").await;
            host("n1", "env-host").await;
            guest("n1", "env-guest").await;
            advisory(&state, CONNECT_ADVISORY, 1).await;
            let ready = &state.catalog_ready;
            let mut events = ready.events.subscribe();
            let catalog: ModelCatalog = serde_json::from_value(fixture("list")).unwrap();
            let replay = async |events: &mut broadcast::Receiver<Scope>| {
                while let Ok(scope) = events.try_recv() {
                    deliver(&state, scope, &catalog).await.unwrap();
                }
            };

            // An Agent that predates the fields refuses them and keeps its last catalog.
            deliver(&state, Scope::All, &catalog).await.unwrap();
            assert_eq!(agent.runs().len(), 2);
            assert!(applied.lock().unwrap().is_empty());

            // Its update reconnects it, which replays the same revision unchanged.
            agent_updated.store(true, Ordering::SeqCst);
            advisory(&state, DISCONNECT_ADVISORY, 1).await;
            advisory(&state, CONNECT_ADVISORY, 2).await;
            replay(&mut events).await;
            assert_eq!(*applied.lock().unwrap(), ["env-guest"]);

            // A host Conn Server that predates the fields gets it once its new release is ready.
            let report = |active: &str| -> orbit_proto::state::NodeState {
                serde_json::from_value(json!({
                    "node":"n1", "observed_at":Utc::now(), "roles":{}, "tools":{}, "settings":"",
                    "conn_server_observation":{"install":"current",
                        "host":{"active":active,"healthy":true,"outcome":"ready"}}
                }))
                .unwrap()
            };
            let (old, new) = (report("release-1"), report("release-2"));
            conn_server_updated.store(true, Ordering::SeqCst);
            ready.reported(Some(&old), &new);
            replay(&mut events).await;
            assert_eq!(*applied.lock().unwrap(), ["env-guest", "env-host"]);
            ready.reported(Some(&new), &new);
            assert!(events.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn model_family_relay_replays_on_rejoin_registration_wake_and_conn_server_restart() {
        let (send, mut calls) = mpsc::unbounded_channel();
        let app = hub(Agent::new(move |_, params| {
            send.send((
                params["environment_id"].clone(),
                params["catalog"]["revision"].clone(),
            ))
            .unwrap();
            Ok(json!({"revision": params["catalog"]["revision"], "applied": false}))
        }));
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            node(&state, "n1", "192.0.2.1").await;
            host("n1", "first").await;
            advisory(&state, CONNECT_ADVISORY, 1).await;
            let catalog = |case: &str| serde_json::from_value::<ModelCatalog>(fixture(case));
            // The catalog is there before anyone follows it.
            let (feed, catalogs) = watch::channel(Some(catalog("list").unwrap()));
            let exercise = async {
                let mut expect = async |env: &str, revision: u64| {
                    let got = tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv())
                        .await
                        .unwrap();
                    assert_eq!(got, Some((json!(env), json!(revision))));
                };
                expect("first", 7).await;
                advisory(&state, DISCONNECT_ADVISORY, 1).await;
                advisory(&state, CONNECT_ADVISORY, 2).await;
                expect("first", 7).await;
                presence::test_go_offline(&state, "n1", Utc::now()).await;
                advisory(&state, CONNECT_ADVISORY, 3).await;
                expect("first", 7).await;

                host("n1", "replacement").await;
                state.catalog_ready.host("n1");
                expect("replacement", 7).await;
                let id = guest("n1", "guest").await;
                state.catalog_ready.instance(id).await;
                expect("guest", 7).await;
                db::instances::set_power(id, "asleep", Utc::now())
                    .await
                    .unwrap();
                feed.send(Some(catalog("pin").unwrap())).unwrap();
                expect("replacement", 12).await;
                // Neither the same catalog nor an older one is sent. The guest below gets the next delivery.
                for case in ["pin", "list"] {
                    feed.send(Some(catalog(case).unwrap())).unwrap();
                    tokio::task::yield_now().await;
                }

                let instance = db::instances::get(id).await.unwrap().unwrap();
                db::transaction(async |_| {
                    crate::operations::power::record_awake(&state, &instance)
                        .await
                        .unwrap();
                    Ok(())
                })
                .await
                .unwrap();
                expect("guest", 12).await;
                let report = serde_json::from_value(json!({
                    "node":"n1", "observed_at":Utc::now(), "roles":{}, "tools":{}, "settings":"",
                    "conn_server_observation":{
                        "install":"current",
                        "instances":{(id.to_string()):{"state":"current","target":"new"}}
                    }
                }))
                .unwrap();
                presence::test_report(&state, report, Utc::now())
                    .await
                    .unwrap();
                expect("guest", 12).await;
                state.catalog_ready.host("n1");
                expect("replacement", 12).await;

                // A change can have failed while the Hub was away from NATS. Only its return replays.
                state.nats_connection.send_replace((1, false));
                tokio::task::yield_now().await;
                state.nats_connection.send_replace((2, true));
                let mut replayed = Vec::new();
                while replayed.len() < 2 {
                    let call =
                        tokio::time::timeout(std::time::Duration::from_secs(5), calls.recv());
                    let (env, revision) = call.await.unwrap().unwrap();
                    assert_eq!(revision, 12);
                    replayed.push(env.as_str().unwrap().to_owned());
                }
                replayed.sort();
                assert_eq!(replayed, ["guest", "replacement"]);
                drop(feed);
            };
            tokio::join!(serve(&state, catalogs), exercise);
        })
        .await;
    }

    /// One host that follows a feed of catalogs, which starts at revision 7.
    struct Followed<'a> {
        state: &'a AppState,
        feed: watch::Sender<Option<ModelCatalog>>,
        calls: &'a mut mpsc::UnboundedReceiver<Value>,
        /// How many hold the readiness when no delivery is in flight.
        idle: usize,
    }

    impl Followed<'_> {
        fn publish(&self, revision: Option<u64>) {
            self.feed.send(revision.map(catalog_at)).unwrap();
        }

        fn ready(&self) {
            self.state.catalog_ready.host("n1");
        }

        /// The revisions sent once the relay has taken all queued readiness and every delivery it started has ended.
        /// A delivery holds a clone of the state, and so of the readiness, until then.
        async fn settled(&mut self) -> Vec<Value> {
            let ready = &self.state.catalog_ready;
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while !ready.events.is_empty() || Arc::strong_count(&ready.hosts) > self.idle {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the relay settles");
            std::iter::from_fn(|| self.calls.try_recv().ok()).collect()
        }

        /// The next revision sent, and any other sent before the relay settles.
        async fn sent(&mut self) -> Vec<Value> {
            let first = tokio::time::timeout(std::time::Duration::from_secs(5), self.calls.recv())
                .await
                .unwrap()
                .unwrap();
            let mut sent = vec![first];
            sent.extend(self.settled().await);
            sent
        }
    }

    fn catalog_at(revision: u64) -> ModelCatalog {
        let mut catalog: ModelCatalog = serde_json::from_value(fixture("list")).unwrap();
        catalog.revision = revision;
        catalog
    }

    async fn follow_host(exercise: impl AsyncFnOnce(Followed<'_>)) {
        let (send, mut calls) = mpsc::unbounded_channel();
        let app = hub(Agent::new(move |_, params| {
            let revision = params["catalog"]["revision"].clone();
            send.send(revision.clone()).unwrap();
            Ok(json!({"revision": revision, "applied": true}))
        }));
        app.scope(async || {
            let state = app.resolve::<AppState>().await;
            node(&state, "n1", "192.0.2.1").await;
            host("n1", "first").await;
            state
                .presence
                .test_put(presence::test_beat("n1"), Utc::now());
            let (feed, catalogs) = watch::channel(Some(catalog_at(7)));
            let followed = Followed {
                state: &state,
                feed,
                calls: &mut calls,
                idle: Arc::strong_count(&state.catalog_ready.hosts),
            };
            tokio::join!(serve(&state, catalogs), exercise(followed));
        })
        .await;
        assert!(calls.try_recv().is_err(), "nothing else was sent");
    }

    #[tokio::test]
    async fn model_family_relay_sends_nothing_after_a_destroy_until_the_next_catalog() {
        follow_host(async |mut host| {
            assert_eq!(host.sent().await, [7]);
            // A destroy takes the catalog away. A Conn Server that becomes ready then gets none.
            host.publish(None);
            host.ready();
            assert!(
                host.settled().await.is_empty(),
                "nothing was sent in between"
            );
            // The next setup's catalog is newer, so the Conn Server that kept revision 7 takes it.
            host.publish(Some(8));
            assert_eq!(host.sent().await, [8]);
        })
        .await;
    }

    #[tokio::test]
    async fn model_family_relay_takes_a_waiting_catalog_before_queued_readiness() {
        follow_host(async |mut host| {
            assert_eq!(host.sent().await, [7]);
            // Both wait when the relay wakes, and it may wake for either. Enough rounds to see both.
            for next in 8..24 {
                // Readiness from before a catalog adds nothing to that catalog's own delivery.
                host.publish(None);
                host.ready();
                host.publish(Some(next));
                assert_eq!(host.sent().await, [next]);
                // Readiness that comes after it replays it.
                host.ready();
                assert_eq!(host.sent().await, [next]);
                // Readiness never replays the catalog that a waiting destroy takes away.
                host.publish(None);
                host.ready();
                assert!(
                    host.settled().await.is_empty(),
                    "a destroyed catalog was sent"
                );
            }
        })
        .await;
    }

    /// A replacement becomes ready while the next catalog waits, and the one delivery for both finds no destination:
    /// its lookup fails, or the host has no registration. Once that is over, an unchanged report recovers it.
    async fn recovers_absorbed_readiness(lookup_fails: bool) {
        let report = |release: u64| -> orbit_proto::state::NodeState {
            serde_json::from_value(json!({
                "node":"n1","observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"current",
                    "host":{"active":format!("release-{release}"),"healthy":true,"outcome":"ready"}}
            }))
            .unwrap()
        };
        let sql = async |statement: &'static str| {
            db::sql(statement).unwrap().statement().await.unwrap();
        };
        follow_host(async |mut relay| {
            assert_eq!(relay.sent().await, [7]);
            let ready = &relay.state.catalog_ready;
            // The relay may wake for the report or for the catalog. Enough rounds to see both.
            for next in 8..24 {
                if lookup_fails {
                    sql("ALTER TABLE conn_node_environments RENAME TO unavailable").await;
                } else {
                    sql("DELETE FROM conn_node_environments").await;
                }
                let now = report(next);
                ready.reported(Some(&report(next - 1)), &now);
                relay.publish(Some(next));
                assert!(relay.settled().await.is_empty());

                if lookup_fails {
                    sql("ALTER TABLE unavailable RENAME TO conn_node_environments").await;
                } else {
                    host("n1", "first").await;
                }
                ready.reported(Some(&now), &now);
                assert_eq!(relay.sent().await, [next]);
                ready.reported(Some(&now), &now);
                assert!(relay.settled().await.is_empty(), "it was acknowledged");
            }
        })
        .await;
    }

    #[tokio::test]
    async fn host_conn_server_replay_absorbed_by_a_catalog_recovers_a_failed_lookup() {
        recovers_absorbed_readiness(true).await;
    }

    #[tokio::test]
    async fn host_conn_server_replay_absorbed_by_a_catalog_recovers_a_missing_registration() {
        recovers_absorbed_readiness(false).await;
    }

    #[test]
    fn model_family_relay_takes_only_the_public_projection() {
        let mut private = fixture("unavailable");
        private["accounts"] = json!(["synthetic-private"]);
        assert!(serde_json::from_value::<ModelCatalog>(private).is_err());
    }
}
