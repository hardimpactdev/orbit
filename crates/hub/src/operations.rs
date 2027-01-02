//! Hub composition of durable Operations.
pub mod converge;
pub(crate) mod provider_template;
pub mod relocate;
pub use orbit_hub_core::operations::*;
#[cfg(test)]
pub use orbit_hub_instances::operations::production;
pub use orbit_hub_instances::operations::{auto_deploy, instances, transfer};
#[cfg(test)]
pub use orbit_hub_nodes::operations::firewall;
pub use orbit_hub_nodes::operations::{clusters, node::*};
#[cfg(test)]
pub use orbit_hub_processes::operations::processes;
pub use orbit_hub_tools::operations::tools;

use crate::{AppState, bootstrap::Target, db, db::Operation};
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

pub async fn resume(state: &AppState) -> db::Result<()> {
    orbit_hub_core::operations::resume(state, resumable).await
}
/// The job of a running durable Operation ([`DURABLE`]), rebuilt from what the Operation stored. None for a short
/// kind, a malformed input, or nodes another job holds.
fn resumable(state: &AppState, op: &Operation) -> Option<Resumed> {
    let s = state.clone();
    Some(match op.kind.as_str() {
        kind::NODE_ADD => {
            let target: Target = serde_json::from_value(op.input.clone()).ok()?;
            let started = op.created_at;
            let check_in_deadline = started + state.node_add_timeout;
            let job: Job = Box::pin(node_add(s, target, started, check_in_deadline));
            Resumed::from(job)
        }
        kind::NODE_CONVERGE => return converge::resume(state, op),
        relocate::KIND => return relocate::resume(state, op),
        kinds::firewall::ALLOW | kinds::firewall::DENY | kinds::firewall::REMOVE => {
            op.input["rule_id"].as_i64()?;
            Resumed::from(
                Box::pin(orbit_hub_nodes::operations::firewall::resume(s, op.clone())) as Job,
            )
        }
        // A queued one claims itself together with its switch.
        kinds::firewall::ACCESS => Resumed::claiming(Box::pin(
            orbit_hub_core::firewall::snapshot::switch::resume(s, op.clone()),
        ) as Job),
        kinds::firewall::UFW_RETIRE => Resumed::claiming(Box::pin(
            orbit_hub_core::firewall::snapshot::switch::retire::resume(s, op.clone()),
        ) as Job),
        kinds::tools::UPDATE
            if op.status == db::Status::Queued
                && op.input["manager"]
                    .as_str()
                    .zip(op.input["package"].as_str())
                    .is_some_and(|(m, p)| db::tools::is_core_tool(m, p))
                && op.input.get("deferred_update").is_some() =>
        {
            let deferred: tools::DeferredUpdate =
                serde_json::from_value(op.input["deferred_update"].clone()).ok()?;
            let node = op.node.clone();
            Resumed::from(Box::pin(async move {
                let node = db::node_ids::require(&node).await.map_err(db_err)?;
                tools::write_deferred_update(s, deferred, vec![crate::locks::Key::node(node)]).await
            }) as Job)
        }
        crate::hub_release::KIND => crate::hub_release::job(&s, op).into(),
        crate::provider_rollout::KIND => {
            Resumed::from(Box::pin(crate::provider_rollout::resume(s, op.clone())) as Job)
        }
        kinds::CI_SCALESET_PROOF => {
            let job: orbit_hub_core::operations::Job =
                Box::pin(orbit_hub_projects::github::scaleset::resume_interrupted_proof(s, op.id));
            job.into()
        }
        kinds::CI_SCALESET_MACOS_NATIVE => {
            let job: orbit_hub_core::operations::Job = Box::pin(
                orbit_hub_projects::github::scaleset::resume_interrupted_macos_assignment(s, op.id),
            );
            job.into()
        }
        kinds::MACOS_IOS_DELIVERY => {
            return crate::hub_release::ios_delivery::resume(state, op);
        }
        kinds::databases::SERVER_TRANSFER => {
            orbit_hub_databases::api::databases::transfer::resume(state, op)?.into()
        }
        _ => return orbit_hub_instances::operations::resumable(state, op).map(Resumed::from),
    })
}

/// Binds the node's bridge-reachable services to its Instance bridge as it is now, after a role that makes the
/// bridge was added or removed: Reverb's listener for Instances (when the node's `websocket`
/// role is active) and each active database server (`database_server.create` again). Each records the bridge address
/// it binds, so an Instance on the node reaches it over the bridge. The agent reads the bridge itself; nothing that
/// already binds it changes.
pub async fn rebind_bridge(state: &AppState, node: &str) -> JobResult {
    let mut out = serde_json::Map::new();
    let websocket = db::get_role(node, "websocket")
        .await
        .map_err(db_err)?
        .is_some_and(|r| r.status == "active");
    if websocket {
        let order = step_order_id(orbit_proto::action::WEBSOCKET_LISTENER, "role-bridge");
        let registry =
            crate::api::websockets::apply_on_order(state.clone(), node.to_owned(), order)
                .await
                .map_err(|e| {
                    e.map_message(|text| format!("websocket listener on {node}: {text}"))
                })?;
        out.insert("registry".into(), registry);
    }
    let mut servers = Vec::new();
    for server in db::databases::list_servers_on_node(node)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter(|s| s.status == "active")
    {
        servers.push(crate::api::databases::rebind_server(state, &server).await?);
    }
    if !servers.is_empty() {
        out.insert("database_servers".into(), Value::Array(servers));
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
mod resume_tests {
    use super::*;
    use crate::{db::Status, hub_release::finish_hub_release};
    use chrono::Utc;
    use uuid::Uuid;

    fn op(kind: &str, input: Value) -> Operation {
        Operation {
            id: Uuid::new_v4(),
            node: "n1".into(),
            kind: kind.into(),
            input,
            status: Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn hub_release_failure_settles_the_record_operation_and_pause_together(
        app: laravel::Application,
    ) {
        use crate::hub_release::{KIND, Outcome, ResultRecord, automation, records};
        let release = app.resolve::<crate::hub_release::Service>().await;
        let commit = "b".repeat(40);
        let previous = "a".repeat(40);
        for (outcome, code) in [
            (Outcome::Failed, "hub.release_prepare_failed"),
            (Outcome::SwitchedBack, "hub.release_switched_back"),
        ] {
            orbit_hub_core::testing::ensure_node("hub").await;
            let (mut op, _) = records::admit(
                "hub",
                records::Admission {
                    commit: &commit,
                    previous: &previous,
                    trigger: records::Trigger::Auto,
                    restore_from: None,
                },
            )
            .await
            .unwrap();
            let result = ResultRecord {
                outcome,
                error_code: Some(code.into()),
                message: Some("The release failed".into()),
                snapshot: None,
            };
            finish_hub_release(&mut op, Ok(json!(result)))
                .await
                .unwrap();

            let record = records::by_operation(op.id).await.unwrap().unwrap();
            let operation = db::get_operation(op.id).await.unwrap().unwrap();
            assert_eq!(operation.kind, KIND);
            assert_eq!(record.outcome, outcome);
            assert_eq!(operation.status, Status::Failed);
            assert_eq!(record.error_code.as_deref(), Some(code));
            assert_eq!(operation.error_code, record.error_code);
            assert_eq!(operation.result.unwrap()["outcome"], outcome.as_str());
            assert_eq!(Some(record.updated_at), operation.finished_at);
            let status = json!(automation::state().await.unwrap().status(&release));
            assert_eq!(status["paused"], true);
            assert_eq!(status["pause"]["reason"], "release_failed");
            assert_eq!(status["pause"]["record"], record.id);
            assert_eq!(status["pause"]["error_code"], code);
            automation::change(automation::Change::Resume)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn every_durable_kind_has_a_recovery_job() {
        let state = AppState::offline().await;
        let node_add = json!({"name": "n", "host": "h", "ssh_port": 22, "ssh_user": "root", "ssh_key": "hub",
            "ssh_host_fingerprint": "SHA256:x", "login_user": "orbit", "http_port": 80, "https_port": 443,
            "harden_ssh": true, "roles": []});
        let transfer_from = |source: &str, destination: &str| {
            json!({"instance_id": 4, "source": source, "destination": destination,
                   "transfer": "0123456789abcdef", "container": "instance-4", "address": "10.0.0.4"})
        };
        let durable = [
            (kind::NODE_ADD, node_add.clone()),
            (
                kinds::HUB_RELEASE,
                json!({"commit": "0000000000000000000000000000000000000000"}),
            ),
            (kinds::instances::CREATE, json!({"instance_id": 4})),
            (
                kinds::instances::DEPLOY,
                json!({"instance_id": 4, "commit": null}),
            ),
            (kinds::INSTANCE_TRANSFER, transfer_from("a", "b")),
            (
                crate::provider_rollout::KIND,
                json!({"target": crate::provider_rollout::Target::core()}),
            ),
            (
                kinds::databases::SERVER_TRANSFER,
                json!({
                    "server_id": 1, "slug": "shop", "driver": "postgres",
                    "source": "a", "destination": "b", "address": "10.0.0.4",
                    "transfer": "0123456789abcdef", "previous": "active", "instance_ids": [4]
                }),
            ),
            (firewall::ALLOW, json!({"rule_id": 3})),
            (firewall::DENY, json!({"rule_id": 3})),
            (firewall::REMOVE, json!({"rule_id": 3})),
            (kinds::firewall::ACCESS, json!({"access": "strict"})),
            (
                kinds::firewall::UFW_RETIRE,
                json!({"ufw_rules_sha256": "ab".repeat(32)}),
            ),
            (kind::NODE_CONVERGE, json!({"roles": null, "full": false})),
            (
                kind::NODE_CONVERGE,
                json!({"roles": ["websocket"], "full": true}),
            ),
            (
                kinds::ROLE_RELOCATE,
                json!({"role": "websocket", "from": "a"}),
            ),
            (
                kinds::CI_SCALESET_PROOF,
                json!({"node": "n1", "run_id": "proof-1"}),
            ),
            (
                kinds::CI_SCALESET_MACOS_NATIVE,
                json!({"node": "nick", "run_id": "nick-1"}),
            ),
        ];
        let mut covered = std::collections::BTreeSet::new();
        for (kind, input) in &durable {
            let job = resumable(&state, &op(kind, input.clone()));
            assert!(job.is_some(), "{kind}");
            covered.insert(*kind);
            drop(job);
        }
        // Every other kind is short: a restart fails it, whatever its input holds.
        for (kind, input) in [
            (kind::NODE_REMOVE, json!({"offline": false, "force": false})),
            (kind::ACTION, json!({"kind": "ping", "params": null})),
            (kind::ROLE_ADD, json!({"role": "database"})),
            (
                kind::ROLE_REMOVE,
                json!({"role": "vpn", "purge_data": false, "previous": "active"}),
            ),
            (kinds::instances::DESTROY, json!({"instance_id": 4})),
            (production::CLONE, json!({"instance_id": 4})),
            (production::ROLLBACK, json!({"instance_id": 4})),
            (production::ENV_SYNC, json!({"instance_id": 4})),
            (power::WAKE, json!({"instance_id": 4})),
            (kind::PROCESS_CREATE, json!({"process": 2, "start": true})),
            (kind::PROCESS_UPDATE, json!({"process": 2})),
            (kind::PROCESS_START, json!({"process": 2})),
            (kind::PROCESS_DESTROY, json!({"process": 2})),
            (tools::INSTALL, json!({"tool_id": 1, "previous": null})),
            (tools::CONVERGE, json!({"tool_ids": [1, 2]})),
            (
                "database_user.create",
                json!({"server_id": 1, "database": "shop", "username": "r", "read_only": false,
                       "replication": false, "attempt": "a"}),
            ),
            ("database.create", json!({"server_id": 1, "slug": "shop"})),
            ("route.create", json!({"route_id": 1})),
            (
                "websocket.app_rotate",
                json!({"name": "chat", "nodes": ["n1"]}),
            ),
            (
                "instance.database_add",
                json!({"instance_id": 4, "slug": "shop", "prefix": "DB"}),
            ),
            ("instance.setup", json!({"instance_id": 4})),
            (
                kinds::CI_SCALESET_PROOF_CLEANUP,
                json!({"operation_id": Uuid::new_v4().to_string(), "node": "sabre"}),
            ),
            (conn::HOLD, json!({"held_id": 1})),
        ] {
            assert!(!DURABLE.contains(&kind), "{kind}");
            assert!(resumable(&state, &op(kind, input)).is_none(), "{kind}");
        }
        // Only a task instance's freeze-only sleep resumes; an operator's or an automatic sleep still ends at a restart.
        assert!(resumable(&state, &op(power::SLEEP, json!({"instance_id": 4}))).is_none());
        assert!(resumable(&state, &op(power::SLEEP, power::frozen_input(4))).is_some());
        covered.insert(power::SLEEP);
        // Without the input fields their job needs.
        assert!(resumable(&state, &op(kind::NODE_ADD, json!({}))).is_none());
        assert!(resumable(&state, &op(kinds::instances::CREATE, json!({}))).is_none());
        assert!(resumable(&state, &op(kinds::INSTANCE_TRANSFER, json!({}))).is_none());
        // Generic iOS delivery is durable and resumes on any named delivery node with validated input.
        let commit = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let ios_input = json!({
            "pipeline_id": "acme-ios",
            "target_id": "acme-ios",
            "device_alias": "primary-phone",
            "repository": "acme/mobile-app",
            "release_id": format!("acme-ios-{commit}"),
            "source_commit": commit,
            "ci_run_id": 900,
            "ci_run_attempt": 1,
            "ci_artifact_id": 4001,
            "idempotency_key": format!("auto:ios:acme-ios:{commit}"),
            "target_agent_sha": null
        });
        let mut delivery_op = op(kinds::MACOS_IOS_DELIVERY, ios_input.clone());
        delivery_op.node = "delivery-mac".into();
        assert!(resumable(&state, &delivery_op).is_some());
        covered.insert(kinds::MACOS_IOS_DELIVERY);
        assert_eq!(covered, DURABLE.into_iter().collect());
        let mut empty_node_op = op(kinds::MACOS_IOS_DELIVERY, ios_input);
        empty_node_op.node = String::new();
        assert!(resumable(&state, &empty_node_op).is_none());
        delivery_op.input = json!({});
        assert!(resumable(&state, &delivery_op).is_none());
        // node.add and node.converge hold their node; a held node cannot resume beside another job.
    }
}
