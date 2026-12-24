//! Brings every online machine to the Hub's approved provider CLIs without an operator.
//!
//! A fleet converge follows a new Hub release only on Linux, and an Agent that starts reporting provider CLIs later is
//! not part of it. This worker compares each machine's own report with the approved set
//! ([`converge::approved_provider_clis`]) and converges the ones that hold another set. A Mac that holds the set retries
//! its own activation on every state tick; a Linux node that could not activate it gets another order. Both wait longer
//! after each order that did not help.
//!
//! New task VMs are clones of a Mac's templates, so each template a runner names is part of that Mac. While its disk is
//! not verified for the approved set it takes no new task, and this worker requests its refresh.

use std::collections::HashMap;
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::provider_cli::Rollout;
use uuid::Uuid;

use crate::{AppState, api, converge, db};

const INTERVAL: Duration = Duration::from_secs(60);
const RETRY_INITIAL_SECS: i64 = 120;
const RETRY_MAX_SECS: i64 = 3600;

/// The orders a machine, or one of its templates, got since it last ran the approved set, and when it may get the next
/// one.
#[derive(Default)]
pub(crate) struct Retry {
    orders: u32,
    next_at: DateTime<Utc>,
}

impl Retry {
    fn ordered(&mut self, now: DateTime<Utc>) {
        self.waits(now);
        self.orders += 1;
    }

    fn waits(&mut self, now: DateTime<Utc>) {
        let wait = RETRY_INITIAL_SECS
            .saturating_mul(1 << self.orders.min(10))
            .min(RETRY_MAX_SECS);
        self.next_at = now + TimeDelta::seconds(wait);
    }
}

/// By node, and by template of a node.
pub(crate) type Retries = HashMap<(String, Option<String>), Retry>;

pub(crate) async fn schedule(state: AppState) {
    let mut retries = Retries::new();
    loop {
        tokio::time::sleep(INTERVAL).await;
        if let Err(error) = pass(&state, &mut retries, Utc::now()).await {
            tracing::error!(%error, "could not read the nodes for the provider CLI rollout");
        }
        if let Err(error) = templates(&state, &mut retries, Utc::now()).await {
            tracing::error!(code = %error.code, "could not refresh the VM templates for the provider CLI rollout");
        }
    }
}

/// Converges each online machine that needs the approved set and is free. Returns the started Operations by node.
async fn pass(
    state: &AppState,
    retries: &mut Retries,
    now: DateTime<Utc>,
) -> db::Result<Vec<(String, Uuid)>> {
    let approved = converge::approved_provider_clis();
    let digest = approved.digest();
    let mut started = Vec::new();
    for node in db::list_nodes(None, i64::MAX as usize).await? {
        let mac = node.platform == "macos";
        if !node.agent || !state.presence.is_online(&node.name) {
            continue;
        }
        // An Agent that reports no provider CLIs predates the approved set, or its machine runs none.
        let needed = state
            .node_states
            .latest(&node.name)
            .and_then(|report| report.provider_clis)
            .is_some_and(|report| {
                report.approved.as_deref() != Some(digest.as_str())
                    || (!mac && report.rollout(approved) != Rollout::Current)
            });
        let key = (node.name.clone(), None);
        if !needed {
            retries.remove(&key);
            continue;
        }
        if retries.get(&key).is_some_and(|r| now < r.next_at)
            || state.locks.has_node_claim(&node.name)
            || db::has_running_node_operation(&node.name).await?
        {
            continue;
        }
        // Without an app role the order carries host work only.
        let roles: Vec<String> = node
            .roles
            .iter()
            .map(|r| r.role.clone())
            .filter(|role| !mac && converge::APP_ROLES.contains(&role.as_str()))
            .collect();
        match api::transaction(async || {
            api::converge::admit_node(state, &node.name, Some(&roles), false).await
        })
        .await
        {
            Ok(admitted) => {
                started.push((node.name.clone(), admitted.operation.id));
                admitted.start(state);
            }
            // Another change took the node first: try again on the next pass.
            Err(error) if error.status() == StatusCode::CONFLICT => continue,
            Err(error) => {
                tracing::warn!(node = node.name, code = %error.code, "could not converge the approved provider CLIs");
            }
        }
        retries.entry(key).or_default().ordered(now);
    }
    Ok(started)
}

/// Requests a refresh of each template that new task VMs clone and that is not verified for the approved set. Its wait
/// starts again while a refresh is open, so a failed one is not repeated at once. Returns the new Operations.
pub(crate) async fn templates(
    state: &AppState,
    retries: &mut Retries,
    now: DateTime<Utc>,
) -> api::ApiResult<Vec<Uuid>> {
    let mut started = Vec::new();
    let Some(tasks) = crate::extensions::registry().find("tasks") else {
        return Ok(started);
    };
    if !db::extensions::is_enabled("tasks").await? {
        return Ok(started);
    }
    let cloned = tasks.vm_templates().await?;
    let host = laravel::resolve::<dyn orbit_extension::Host>().await?;
    for node in host.mac_task_nodes().await? {
        // An agent from before this evidence cannot install the approved set in a template either.
        let Some(ready) = &node.ready_templates else {
            continue;
        };
        if !node.online || !node.in_mac_task_pool() {
            continue;
        }
        for name in node
            .vm_templates
            .iter()
            .filter(|name| cloned.contains(name))
        {
            let key = (node.name.clone(), Some(name.clone()));
            if ready.contains(name) {
                retries.remove(&key);
                continue;
            }
            if retries.get(&key).is_some_and(|r| now < r.next_at) {
                continue;
            }
            match api::converge::refresh_provider_template(state, &node.name, name).await {
                Ok((op, true)) => {
                    started.push(op.id);
                    retries.entry(key).or_default().ordered(now);
                }
                Ok((_, false)) => retries.entry(key).or_default().waits(now),
                // The Mac went offline or lost its keys: try again on the next pass.
                Err(error) if error.status() == StatusCode::CONFLICT => {}
                Err(error) => {
                    tracing::warn!(node = node.name, code = %error.code, "could not refresh a VM template");
                    retries.entry(key).or_default().ordered(now);
                }
            }
        }
    }
    Ok(started)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use laravel::Application;
    use orbit_proto::{
        action,
        provider_cli::{ApprovedSet, HostUse, INSTALL_FAILED, Report},
        state::NodeState,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::api::tests::{TestState, finished, state};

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
        let mut earlier = converge::approved_provider_clis().clone();
        earlier.claude.version = "0.0.1".into();
        let earlier = Report {
            approved: Some(earlier.digest()),
            active: earlier.versions(),
            failed: None,
            host: None,
        };
        let hosting = Report {
            host: Some(HostUse::Managed),
            ..earlier.clone()
        };
        // A Mac without a Remote Control setting, a Linux app node, a Linux machine without roles whose own Conn
        // service lives outside the Station release tree, and an Agent from before the approved set.
        machine(&state, "mac", "macos", Some(hosting.clone())).await;
        machine(&state, "solo", "linux", Some(hosting)).await;
        machine(&state, "dev", "linux", Some(earlier)).await;
        machine(&state, "old", "linux", None).await;
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();

        let mut retries = Retries::new();
        let now = Utc::now();
        let mut started = pass(&state, &mut retries, now).await.unwrap();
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
        assert_eq!(pass(&state, &mut retries, now).await.unwrap(), []);
        let later = now + TimeDelta::seconds(RETRY_INITIAL_SECS);
        let again = pass(&state, &mut retries, later).await.unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].0, "dev");
        finished(&state, &again[0].1.to_string()).await;
        assert_eq!(pass(&state, &mut retries, later).await.unwrap(), []);
    }
}
