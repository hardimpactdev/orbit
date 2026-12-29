//! The access-removal hook that ends Remote Control and device connections a revocation no longer allows.
//!
//! A Remote Control viewer connects from its node's WireGuard address to an Instance's Remote Control route on the Mac
//! host that runs the Instance. A connect token lives [`orbit_proto::remote_control::LIFETIME_SECS`], so removing the
//! grant alone would leave an open connection, and a token minted just before the removal, working. This hook sends
//! `remote_control.drop_peer` to the Mac hosts concerned: each closes the peer's live Remote Control connections and
//! refuses the peer for [`orbit_proto::remote_control::DROP_REFUSAL_SECS`]. The guest takes no part. One drop covers the
//! host's screen, its device relay and its VMs, so a Mac gets it whichever of Screen and Simulators is on.
//!
//! - **Grant removal** (`consumer` → `serving`): to `serving` when it is a Mac host. A grant to the Hub node reaches
//!   every node, so its removal goes to every Mac host.
//! - **Identity change** and **node removal**: to every Mac host other than the node itself, with the address the
//!   node has *before* the change. Both callers run the hooks before they write the new identity or delete the node.
//!
//! The hook keeps no record: running the removal again, after the grant is gone, sends the drop again.

use futures::future::{BoxFuture, join_all};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::access::{
    self, AccessRemovalHook, HookFuture, Revocation, RevokeFailure, RevokeFailureCode as Code,
    RevokeFuture, RevokeTargetKind as Kind,
};
use crate::db;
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
                tracing::warn!(%host, %error, "Remote Control drop failed");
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

/// Drops the revoked node's live Remote Control connections on the Mac hosts concerned.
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

/// One drop: the peer's WireGuard address and the hosts to send it to.
#[derive(Debug, PartialEq, Eq)]
struct Drop {
    peer_ip: String,
    hosts: Vec<String>,
}

/// Mac Orbit Agents serve VM routes and the device relay, so every enrolled Mac counts, whatever its switches say.
/// `devices` alone adds none: a Mac without an agent gets no converge and no device token, and no order can reach it.
/// Include every Mac opted into Screen even when it has no VM routes.
async fn mac_hosts() -> db::Result<Vec<String>> {
    let rows = db::sql(
        "SELECT name FROM nodes WHERE platform = 'macos'
            AND (agent = 1 OR json_extract(settings, '$.remote_control') = 1) ORDER BY name",
    )?
    .select()
    .await?;
    rows.iter().map(|row| row.try_get(0)).collect()
}

/// What `change` of `node` drops, read before the change is written. `None` when nothing needs dropping: the node has
/// no WireGuard address, or the grant's serving node is no Mac host.
async fn planned(state: &AppState, node: &str, change: Revocation<'_>) -> db::Result<Option<Drop>> {
    let Some(peer_ip) = db::get_node(node).await?.and_then(|n| n.wireguard_ip) else {
        return Ok(None);
    };
    let hosts = match change {
        // A grant to itself counts: it is what lets a Mac open its own screen or devices.
        Revocation::Grant { serving } => {
            let hosts = mac_hosts().await?;
            if access::hub_node(state).await?.as_deref() == Some(serving) {
                hosts
            } else {
                hosts.into_iter().filter(|host| host == serving).collect()
            }
        }
        Revocation::Identity | Revocation::Removal { .. } => mac_hosts()
            .await?
            .into_iter()
            .filter(|host| host != node)
            .collect(),
    };
    Ok((!hosts.is_empty()).then_some(Drop { peer_ip, hosts }))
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
            let drop = match planned(state, node, change).await {
                Ok(Some(drop)) => drop,
                Ok(None) => return Ok(()),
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
            let params = json!({"peer_ip": drop.peer_ip});
            let failures: Vec<RevokeFailure> = join_all(drop.hosts.iter().map(|host| {
                let params = params.clone();
                async move {
                    self.sender
                        .drop_peer(state, host, params)
                        .await
                        .map_err(|code| RevokeFailure::new(Kind::RemoteControl, host, None, code))
                }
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
        assert_eq!(recorder.sent(), drops(&["nick", "studio"], "10.44.0.30"));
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
                "reason": "The Mac host's Remote Control could not be reached.",
            }])
        );
        // nick's drop went through; only studio failed.
        assert_eq!(recorder.sent(), drops(&["nick", "studio"], "10.44.0.30"));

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
        assert_eq!(recorder.sent(), drops(&["nick", "studio"], "10.44.0.30"));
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
