//! The access-removal hook that ends Remote Control, device and Terminal connections a revocation no longer allows.
//!
//! A Remote Control viewer connects from its node's WireGuard address to a host: a Mac, for its screen, its devices and
//! its VMs, or a node with Terminal on. A connect token lives [`orbit_proto::remote_control::LIFETIME_SECS`], so removing
//! the grant alone would leave an open connection, and a token minted just before the removal, working. This hook sends
//! `remote_control.drop_peer` once to each host concerned: it closes the peer's live connections and refuses the peer for
//! [`orbit_proto::remote_control::DROP_REFUSAL_SECS`]. The guest takes no part. [`DropPeerScope`] says which connections:
//!
//! - **Grant removal** (`consumer` → `serving`): all of them on `serving` when it is a Mac host, and Terminal when it is a
//!   Linux node with Terminal on.
//! - **Hub access removal** (a grant whose `serving` is the Hub node): it reached every Mac host, so each drops all but
//!   Terminal. Terminal needs a grant to its own node, so only the Hub node drops that, when it has it on.
//! - **Identity change** and **node removal**: all of them on every Mac host and every node with Terminal on, other than
//!   the node itself, with the address the node has *before* the change. Both callers run the hooks before they write
//!   the new identity or delete the node.
//!
//! The hook keeps no record: running the removal again, after the grant is gone, sends the drop again.

use futures::future::{BoxFuture, join_all};
use orbit_proto::remote_control::DropPeerScope;
use orbit_proto::{REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY, action};
use serde_json::{Value, json};

use crate::access::{
    self, AccessRemovalHook, HookFuture, Revocation, RevokeFailure, RevokeFailureCode as Code,
    RevokeFuture, RevokeTargetKind as Kind,
};
use crate::db;
use crate::presence::Liveness;
use crate::state::AppState;

/// Sends one `remote_control.drop_peer` to a host.
pub trait DropSender: Send + Sync {
    /// Sends `params` to `host`'s Orbit Agent and waits for its answer.
    fn drop_peer<'a>(
        &'a self,
        state: &'a AppState,
        host: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<(), Code>>;
}

/// Sends the drop as an order of its own, with a fresh id each time, so a repeated revocation is never answered by an
/// earlier receipt.
pub struct Orders;

impl DropSender for Orders {
    fn drop_peer<'a>(
        &'a self,
        state: &'a AppState,
        host: &'a str,
        params: Value,
    ) -> BoxFuture<'a, Result<(), Code>> {
        Box::pin(async move {
            crate::operations::send_order(
                state,
                host,
                action::REMOTE_CONTROL_DROP_PEER,
                params,
                uuid::Uuid::new_v4().to_string(),
            )
            .await
            .map(|_| ())
            .map_err(|error| {
                // The code alone: the text is the agent's own and could quote anything.
                tracing::warn!(%host, code = error.code(), "Remote Control drop failed");
                failure_code(error.code())
            })
        })
    }
}

/// The client code for a drop that failed with `code`.
fn failure_code(code: &str) -> Code {
    match code {
        "operation.timed_out" => Code::Timeout,
        "node.offline" | "node.not_found" => Code::Unreachable,
        _ => Code::Rejected,
    }
}

/// Drops the revoked node's live Remote Control connections on the hosts concerned.
pub struct AccessRemoval<S = Orders> {
    sender: S,
}

impl AccessRemoval {
    pub const fn new() -> Self {
        Self { sender: Orders }
    }
}

impl Default for AccessRemoval {
    fn default() -> Self {
        Self::new()
    }
}

impl<S: DropSender> AccessRemoval<S> {
    pub const fn with_sender(sender: S) -> Self {
        Self { sender }
    }
}

/// A node that can hold a peer's Remote Control connections.
struct Host {
    name: String,
    /// It serves its screen, devices or VMs.
    ///
    /// Mac Orbit Agents serve VM routes and the device relay, so every enrolled Mac counts, whatever its switches say.
    /// `devices` alone adds none: a Mac without an agent gets no converge and no device token, and no order can reach it.
    /// A Mac opted into Screen counts even when it has no VM routes.
    mac: bool,
    /// It has Terminal on.
    terminal: bool,
}

async fn hosts() -> db::Result<Vec<Host>> {
    let rows = db::sql(
        "SELECT name, mac, terminal FROM (
            SELECT name,
                platform = 'macos' AND (agent = 1 OR json_extract(settings, '$.remote_control') IS 1) AS mac,
                json_extract(settings, '$.remote_control_terminal') IS 1 AS terminal
            FROM nodes)
         WHERE mac OR terminal ORDER BY name",
    )?
    .select()
    .await?;
    rows.iter()
        .map(|row| {
            Ok(Host {
                name: row.try_get(0)?,
                mac: row.try_get(1)?,
                terminal: row.try_get(2)?,
            })
        })
        .collect()
}

impl Host {
    /// Which of `node`'s connections here `change` ends. `hub` is the Hub node.
    fn scope(
        &self,
        node: &str,
        change: Revocation<'_>,
        hub: Option<&str>,
    ) -> Option<DropPeerScope> {
        let (mac, terminal) = match change {
            // The Hub grant reached every Mac host. For Terminal it counts on the Hub node alone.
            Revocation::Grant { serving } if hub == Some(serving) => {
                (self.mac, self.terminal && self.name == serving)
            }
            // A grant to itself counts: it is what lets a Mac open its own screen or devices.
            Revocation::Grant { serving } if self.name != serving => return None,
            // One order without a scope for a Mac, which an agent that ignores scopes reads the same way.
            Revocation::Grant { .. } => (self.mac, true),
            Revocation::Identity | Revocation::Removal { .. } => {
                return (self.name != node).then_some(DropPeerScope::All);
            }
        };
        match (mac, terminal) {
            (true, true) => Some(DropPeerScope::All),
            (true, false) => Some(DropPeerScope::Host),
            (false, true) => Some(DropPeerScope::Terminal),
            (false, false) => None,
        }
    }
}

/// One drop to send.
struct Drop {
    host: String,
    params: Value,
    /// Whether to send it. A Terminal node that is not online fails as unreachable without an order.
    reachable: bool,
}

/// What `change` of `node` drops, read before the change is written. Nothing when the node has no WireGuard address.
async fn planned(state: &AppState, node: &str, change: Revocation<'_>) -> db::Result<Vec<Drop>> {
    let Some(peer_ip) = db::get_node(node).await?.and_then(|n| n.wireguard_ip) else {
        return Ok(Vec::new());
    };
    let hub = access::hub_node(state).await?;
    let mut drops = Vec::new();
    for host in hosts().await? {
        let Some(scope) = host.scope(node, change, hub.as_deref()) else {
            continue;
        };
        let mut reachable = true;
        if !host.mac {
            let Some(record) = db::get_node(&host.name).await? else {
                continue;
            };
            reachable = state.presence.of(&record) == Liveness::Online;
            // Its agent cannot run Terminal, so there is no session to end.
            if reachable
                && state
                    .node_states
                    .reported_without(&host.name, REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY)
            {
                continue;
            }
        }
        let mut params = json!({"peer_ip": peer_ip});
        if scope != DropPeerScope::All {
            params["scope"] = json!(scope);
        }
        drops.push(Drop {
            host: host.name,
            params,
            reachable,
        });
    }
    Ok(drops)
}

impl<S: DropSender> AccessRemovalHook for AccessRemoval<S> {
    fn removed<'a>(&'a self, _consumer: &'a str, _serving: &'a str) -> HookFuture<'a> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn revoke<'a>(
        &'a self,
        state: &'a AppState,
        node: &'a str,
        change: Revocation<'a>,
    ) -> RevokeFuture<'a> {
        Box::pin(async move {
            let drops = match planned(state, node, change).await {
                Ok(drops) => drops,
                Err(err) => {
                    tracing::error!(%node, %err, "reading the Remote Control drop targets failed");
                    let serving = match change {
                        Revocation::Grant { serving } => serving,
                        Revocation::Identity | Revocation::Removal { .. } => node,
                    };
                    return Err(vec![RevokeFailure::new(
                        Kind::RemoteControl,
                        serving,
                        None,
                        Code::Internal,
                    )]);
                }
            };
            let failures: Vec<RevokeFailure> = join_all(drops.into_iter().map(async |drop| {
                let sent = if drop.reachable {
                    self.sender.drop_peer(state, &drop.host, drop.params).await
                } else {
                    tracing::warn!(host = %drop.host, "Remote Control drop not sent: the node is not online");
                    Err(Code::Unreachable)
                };
                sent.map_err(|code| RevokeFailure::new(Kind::RemoteControl, &drop.host, None, code))
            }))
            .await
            .into_iter()
            .filter_map(Result::err)
            .collect();
            if failures.is_empty() {
                Ok(())
            } else {
                Err(failures)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use chrono::Utc;
    use laravel::Application;

    use super::*;
    use crate::testing::SERVING_NODE;

    /// Records every drop it is asked to send, and fails the hosts it was told to fail.
    #[derive(Clone, Default)]
    struct Recorder {
        sent: Arc<Mutex<Vec<(String, Value)>>>,
        failing: Arc<Mutex<HashSet<String>>>,
    }

    impl Recorder {
        fn sent(&self) -> Vec<(String, Value)> {
            let mut sent = self.sent.lock().unwrap().clone();
            sent.sort_by(|a, b| a.0.cmp(&b.0));
            sent
        }

        fn clear(&self) {
            self.sent.lock().unwrap().clear();
        }

        fn fail(&self, host: &str) {
            self.failing.lock().unwrap().insert(host.to_owned());
        }

        fn heal(&self) {
            self.failing.lock().unwrap().clear();
        }
    }

    impl DropSender for Recorder {
        fn drop_peer<'a>(
            &'a self,
            _state: &'a AppState,
            host: &'a str,
            params: Value,
        ) -> BoxFuture<'a, Result<(), Code>> {
            self.sent.lock().unwrap().push((host.to_owned(), params));
            let failed = self.failing.lock().unwrap().contains(host);
            Box::pin(std::future::ready(if failed {
                Err(Code::Unreachable)
            } else {
                Ok(())
            }))
        }
    }

    /// The Hub's state with this hook alone, sending through `recorder`.
    async fn hooked(app: &Application, recorder: &Recorder) -> AppState {
        let mut state: AppState = (*crate::testing::state(app).await).clone();
        state.access_hooks = Arc::new(vec![Arc::new(AccessRemoval::with_sender(recorder.clone()))]);
        state
    }

    async fn node(name: &str, ip: &str, platform: &str, agent: bool) {
        db::sql(
            "INSERT INTO nodes (id, name, host, wireguard_ip, platform, agent, created_at)
             VALUES (?6, ?1, ?2, ?2, ?3, ?4, ?5)",
        )
        .unwrap()
        .bind(name)
        .bind(ip)
        .bind(platform)
        .bind(agent)
        .bind(db::ts(Utc::now()))
        .bind(crate::node_id::NodeId::new().to_string())
        .update()
        .await
        .unwrap();
    }

    /// Mac hosts `nick` and `studio`, a Linux host `beast`, the Hub node, and operator node `phone`.
    async fn fleet() {
        crate::testing::record_serving().await;
        node("nick", "10.44.0.9", "macos", true).await;
        node("studio", "10.44.0.10", "macos", true).await;
        node("beast", "10.44.0.2", "linux", true).await;
        node("phone", "10.44.0.30", "ipados", false).await;
    }

    fn drops(hosts: &[&str], peer_ip: &str) -> Vec<(String, Value)> {
        hosts
            .iter()
            .map(|host| ((*host).to_owned(), json!({"peer_ip": peer_ip})))
            .collect()
    }

    fn scoped(hosts: &[&str], peer_ip: &str, scope: &str) -> Vec<(String, Value)> {
        hosts
            .iter()
            .map(|host| {
                (
                    (*host).to_owned(),
                    json!({"peer_ip": peer_ip, "scope": scope}),
                )
            })
            .collect()
    }

    /// Stores the switch as the settings of a release that has it do.
    async fn terminal(name: &str, on: bool) {
        db::sql(
            "UPDATE nodes SET agent = 1,
                settings = json_set(settings, '$.remote_control_terminal', json(?2)) WHERE name = ?1",
        )
        .unwrap()
        .bind(name)
        .bind(if on { "true" } else { "false" })
        .update()
        .await
        .unwrap();
    }

    /// `name` is online, and its agent reported whether it can run Terminal.
    fn online(state: &AppState, name: &str, capable: bool) {
        state
            .presence
            .test_put(crate::presence::test_beat(name), Utc::now());
        let capabilities = if capable {
            vec![REMOTE_CONTROL_TERMINAL_CONVERGE_CAPABILITY.to_owned()]
        } else {
            Vec::new()
        };
        state.node_states.record_known_roles(
            name,
            orbit_proto::state::KnownRoles {
                capabilities,
                ..Default::default()
            },
        );
    }

    /// [`fleet`] with Terminal on for `beast` and a second Linux node `shark`, both online and able to run it.
    async fn terminal_fleet(state: &AppState) {
        fleet().await;
        node("shark", "10.44.0.3", "linux", true).await;
        for name in ["beast", "shark"] {
            terminal(name, true).await;
            online(state, name, true);
        }
    }

    const HUB_GRANT: Revocation<'static> = Revocation::Grant {
        serving: SERVING_NODE,
    };

    /// The failures of a refused revocation as (host, code, reason).
    fn failed(error: &crate::api::ApiError) -> Vec<(String, String, String)> {
        assert_eq!(error.status(), axum::http::StatusCode::BAD_GATEWAY);
        assert_eq!(error.code, "node_access.revoke_failed");
        let body = error.body();
        let text = |failure: &Value, key: &str| failure[key].as_str().unwrap().to_owned();
        body["error"]["details"]["failures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|failure| {
                assert_eq!(failure["kind"], "remote_control");
                (
                    text(failure, "serving_node"),
                    text(failure, "code"),
                    text(failure, "reason"),
                )
            })
            .collect()
    }

    fn unreachable(host: &str) -> (String, String, String) {
        (
            host.to_owned(),
            "unreachable".to_owned(),
            "The host's Remote Control could not be reached.".to_owned(),
        )
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_direct_grant_sends_one_drop_scoped_to_what_the_node_serves(
        app: Application,
    ) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        node("quiet", "10.44.0.4", "linux", true).await;
        terminal("quiet", false).await;
        online(&state, "quiet", true);
        // A Mac with Terminal on too gets one order for everything.
        terminal("studio", true).await;

        for (serving, expected) in [
            ("beast", scoped(&["beast"], "10.44.0.30", "terminal")),
            ("nick", drops(&["nick"], "10.44.0.30")),
            ("studio", drops(&["studio"], "10.44.0.30")),
            ("quiet", vec![]),
        ] {
            recorder.clear();
            access::revoke_identity(&state, "phone", Revocation::Grant { serving })
                .await
                .unwrap();
            assert_eq!(recorder.sent(), expected, "{serving}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_hub_access_spares_terminal_on_other_nodes(app: Application) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        terminal("studio", true).await;
        access::revoke_identity(&state, "phone", HUB_GRANT)
            .await
            .unwrap();
        let macs = scoped(&["nick", "studio"], "10.44.0.30", "host");
        assert_eq!(recorder.sent(), macs);

        // The same grant is the direct one to the Hub node.
        terminal(SERVING_NODE, true).await;
        online(&state, SERVING_NODE, true);
        recorder.clear();
        access::revoke_identity(&state, "phone", HUB_GRANT)
            .await
            .unwrap();
        let mut expected = scoped(&[SERVING_NODE], "10.44.0.30", "terminal");
        expected.extend(macs);
        assert_eq!(recorder.sent(), expected);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_a_mac_hub_with_terminal_gets_one_drop_for_both(
        app: Application,
    ) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        fleet().await;
        terminal(SERVING_NODE, true).await;
        db::sql("UPDATE nodes SET platform = 'macos' WHERE name = ?1")
            .unwrap()
            .bind(SERVING_NODE)
            .update()
            .await
            .unwrap();
        access::revoke_identity(&state, "phone", HUB_GRANT)
            .await
            .unwrap();
        let mut expected = drops(&[SERVING_NODE], "10.44.0.30");
        expected.extend(scoped(&["nick", "studio"], "10.44.0.30", "host"));
        assert_eq!(recorder.sent(), expected);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_identity_and_removal_reach_each_terminal_node_once(
        app: Application,
    ) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        terminal("studio", true).await;
        for change in [
            Revocation::Identity,
            Revocation::Removal { offline: false },
            Revocation::Removal { offline: true },
        ] {
            for (changed, hosts, ip) in [
                (
                    "phone",
                    &["beast", "nick", "shark", "studio"][..],
                    "10.44.0.30",
                ),
                ("beast", &["nick", "shark", "studio"], "10.44.0.2"),
                ("studio", &["beast", "nick", "shark"], "10.44.0.10"),
            ] {
                recorder.clear();
                access::revoke_identity(&state, changed, change)
                    .await
                    .unwrap();
                assert_eq!(recorder.sent(), drops(hosts, ip), "{changed} {change:?}");
            }
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_an_offline_or_unknown_terminal_node_fails_closed(
        app: Application,
    ) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        // Its last report said it cannot run Terminal, which counts only while it is online.
        online(&state, "beast", false);
        crate::presence::test_go_offline(&state, "beast", Utc::now()).await;
        node("new", "10.44.0.5", "linux", true).await;
        terminal("new", true).await;

        for serving in ["beast", "new"] {
            let error = access::revoke_identity(&state, "phone", Revocation::Grant { serving })
                .await
                .unwrap_err();
            assert_eq!(failed(&error), [unreachable(serving)]);
        }
        assert_eq!(recorder.sent(), []);

        // The hosts that can be told are, whatever the others do.
        let error = access::revoke_identity(&state, "phone", Revocation::Identity)
            .await
            .unwrap_err();
        assert_eq!(failed(&error), [unreachable("beast"), unreachable("new")]);
        assert_eq!(
            recorder.sent(),
            drops(&["nick", "shark", "studio"], "10.44.0.30")
        );

        recorder.clear();
        for name in ["beast", "new"] {
            online(&state, name, true);
        }
        access::revoke_identity(&state, "phone", Revocation::Identity)
            .await
            .unwrap();
        assert_eq!(
            recorder.sent(),
            drops(&["beast", "new", "nick", "shark", "studio"], "10.44.0.30")
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_skips_only_an_online_node_that_reported_without_terminal(
        app: Application,
    ) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        online(&state, "beast", false);
        let beast = Revocation::Grant { serving: "beast" };
        access::revoke_identity(&state, "phone", beast)
            .await
            .unwrap();
        assert_eq!(recorder.sent(), []);

        // One that connected and has not reported yet may run Terminal, so it is told.
        state.node_states.forget("beast");
        access::revoke_identity(&state, "phone", beast)
            .await
            .unwrap();
        assert_eq!(
            recorder.sent(),
            scoped(&["beast"], "10.44.0.30", "terminal")
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_a_failed_terminal_drop_is_sent_again(app: Application) {
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        terminal_fleet(&state).await;
        recorder.fail("beast");
        let beast = Revocation::Grant { serving: "beast" };
        let error = access::revoke_identity(&state, "phone", beast)
            .await
            .unwrap_err();
        assert_eq!(failed(&error), [unreachable("beast")]);
        let expected = scoped(&["beast"], "10.44.0.30", "terminal");
        assert_eq!(recorder.sent(), expected);
        recorder.clear();
        recorder.heal();
        access::revoke_identity(&state, "phone", beast)
            .await
            .unwrap();
        assert_eq!(recorder.sent(), expected);
    }

    /// The agent's own text reaches neither the answer nor the log, through the real sender.
    #[test]
    fn remote_control_revoke_keeps_the_agents_text_out_of_errors_and_logs() {
        const SECRET: &str = "synthetic-terminal-secret";
        let log = crate::operations::tests::Captured::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        let ran = crate::operations::tests::with_captured(
            "remote_control_revoke::tests::remote_control_revoke_keeps_the_agents_text_out_of_errors_and_logs",
            subscriber,
            || {
                let app = crate::testing::testing_with(|state| {
                    let agent = crate::bus::fake::Agent::new(|_, _| {
                        Err(orbit_proto::ActionError::coded("terminal.failed", SECRET))
                    });
                    state.bus = Arc::new(
                        crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
                            .with_agent(agent),
                    );
                    state.access_hooks = Arc::new(vec![Arc::new(AccessRemoval::new())]);
                });
                laravel::testing::__run(app.scope(async || {
                    let state: AppState = (*crate::testing::state(&app).await).clone();
                    terminal_fleet(&state).await;
                    let agent = state.bus.agent().unwrap();
                    db::record_seal_key("beast", &agent.seal_key("beast"))
                        .await
                        .unwrap();
                    let beast = Revocation::Grant { serving: "beast" };
                    let error = access::revoke_identity(&state, "phone", beast)
                        .await
                        .unwrap_err();
                    assert_eq!(agent.runs().len(), 1);
                    let failures = failed(&error);
                    assert_eq!(
                        (failures[0].0.as_str(), failures[0].1.as_str()),
                        ("beast", "rejected")
                    );
                    assert!(!error.body().to_string().contains(SECRET));
                }));
            },
        );
        if !ran {
            return;
        }
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("Remote Control drop failed"), "{log}");
        assert!(log.contains("terminal.failed"), "{log}");
        assert!(!log.contains(SECRET), "{log}");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_opted_in_host_without_vms(app: Application) {
        fleet().await;
        node("mini", "10.44.0.11", "macos", false).await;
        db::node_settings::set_settings(
            "mini",
            &orbit_proto::RoleSettings {
                remote_control: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        access::revoke_identity(&state, "phone", Revocation::Grant { serving: "mini" })
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["mini"], "10.44.0.30"));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn devices_grant_loss_reaches_an_enrolled_mac_with_screen_off(app: Application) {
        fleet().await;
        node("mini", "10.44.0.11", "macos", true).await;
        node("agentless", "10.44.0.12", "macos", false).await;
        for name in ["mini", "agentless"] {
            db::node_settings::set_settings(
                name,
                &orbit_proto::RoleSettings {
                    remote_control: Some(false),
                    devices: Some(true),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        }
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        for (serving, hosts) in [("mini", &["mini"][..]), ("agentless", &[][..])] {
            recorder.clear();
            access::revoke_identity(&state, "phone", Revocation::Grant { serving })
                .await
                .unwrap();
            assert_eq!(recorder.sent(), drops(hosts, "10.44.0.30"), "{serving}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_grant_removal_drops_on_the_serving_host(app: Application) {
        fleet().await;
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;

        access::revoke_identity(&state, "nick", Revocation::Grant { serving: "studio" })
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["studio"], "10.44.0.9"));

        // A Mac that loses its grant to itself drops its own viewer.
        recorder.clear();
        access::revoke_identity(&state, "nick", Revocation::Grant { serving: "nick" })
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["nick"], "10.44.0.9"));

        // A serving node that is no Mac host runs no Remote Control route.
        recorder.clear();
        for serving in ["beast", "phone"] {
            access::revoke_identity(&state, "nick", Revocation::Grant { serving })
                .await
                .unwrap();
        }
        assert_eq!(recorder.sent(), []);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_a_grant_to_the_hub_node_fans_out_to_every_mac_host(
        app: Application,
    ) {
        fleet().await;
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        access::revoke_identity(
            &state,
            "phone",
            Revocation::Grant {
                serving: SERVING_NODE,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            recorder.sent(),
            scoped(&["nick", "studio"], "10.44.0.30", "host")
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_identity_change_drops_the_old_address_everywhere_else(
        app: Application,
    ) {
        fleet().await;
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        access::revoke_identity(&state, "nick", Revocation::Identity)
            .await
            .unwrap();
        // The hooks run before the new address is written: the drop names the address the node had.
        db::access::set_address("nick", Some("10.44.0.99"))
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["studio"], "10.44.0.9"));
        assert_eq!(
            db::get_node("nick")
                .await
                .unwrap()
                .unwrap()
                .wireguard_ip
                .as_deref(),
            Some("10.44.0.99")
        );

        // An operator node's identity change reaches every Mac host.
        recorder.clear();
        access::revoke_identity(&state, "phone", Revocation::Identity)
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["nick", "studio"], "10.44.0.30"));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_node_removal_drops_the_node_on_every_other_mac_host(
        app: Application,
    ) {
        fleet().await;
        let recorder = Recorder::default();
        let state = hooked(&app, &recorder).await;
        for offline in [false, true] {
            recorder.clear();
            access::revoke_identity(&state, "beast", Revocation::Removal { offline })
                .await
                .unwrap();
            assert_eq!(recorder.sent(), drops(&["nick", "studio"], "10.44.0.2"));
        }
        recorder.clear();
        access::revoke_identity(&state, "studio", Revocation::Removal { offline: true })
            .await
            .unwrap();
        assert_eq!(recorder.sent(), drops(&["nick"], "10.44.0.10"));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn remote_control_revoke_partial_failure_is_502_and_a_retry_after_deletion_drops_again(
        app: Application,
    ) {
        fleet().await;
        db::access::add_grant("phone", SERVING_NODE, Utc::now())
            .await
            .unwrap();
        let recorder = Recorder::default();
        recorder.fail("studio");
        let state = hooked(&app, &recorder).await;

        // The grant is deleted first, as the route does, then the hooks run.
        assert!(
            db::access::remove_grant("phone", SERVING_NODE)
                .await
                .unwrap()
        );
        let error = access::revoke_identity(
            &state,
            "phone",
            Revocation::Grant {
                serving: SERVING_NODE,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), axum::http::StatusCode::BAD_GATEWAY);
        assert_eq!(error.code, "node_access.revoke_failed");
        assert_eq!(
            error.body()["error"]["details"]["failures"],
            json!([{
                "kind": "remote_control",
                "serving_node": "studio",
                "code": "unreachable",
                "reason": "The host's Remote Control could not be reached.",
            }])
        );
        // nick's drop went through; only studio failed.
        assert_eq!(
            recorder.sent(),
            scoped(&["nick", "studio"], "10.44.0.30", "host")
        );

        // Repeating the removal finds the grant already gone and still sends the drop.
        recorder.clear();
        recorder.heal();
        assert!(
            !db::access::remove_grant("phone", SERVING_NODE)
                .await
                .unwrap()
        );
        access::revoke_identity(
            &state,
            "phone",
            Revocation::Grant {
                serving: SERVING_NODE,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            recorder.sent(),
            scoped(&["nick", "studio"], "10.44.0.30", "host")
        );
    }

    #[test]
    fn remote_control_revoke_failure_codes_follow_the_order_error() {
        assert_eq!(failure_code("operation.timed_out"), Code::Timeout);
        assert_eq!(failure_code("node.offline"), Code::Unreachable);
        assert_eq!(
            failure_code("remote_control.params_invalid"),
            Code::Rejected
        );
    }
}
