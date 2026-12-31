//! An Instance's explicit dependencies on standalone Docker Processes owned by a Node.

use std::{collections::BTreeSet, net::Ipv4Addr};

use crate::validation::process::valid_env_name;
use axum::{
    Extension, Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use laravel::container::Inject;
use orbit_hub_core::firewall::paths;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    access::{Caller, Scope},
    api::{ApiError, ApiResult, accepted, data, processes::docker, require_access},
    db::{
        self,
        node_services::{self as targets, Target},
        processes,
    },
    operations::{
        self,
        attach::{self, Change},
        instances,
    },
};

pub use orbit_hub_core::operations::kinds::NODE_SERVICE_ATTACH as ATTACH;
pub use orbit_hub_core::operations::kinds::NODE_SERVICE_DETACH as DETACH;

pub(super) fn routes(route: &mut crate::api::Api<'_>) {
    let path = "/instances/{instance}/node-service-targets";
    route.get("instance:node-service:list", path, list);
    route.post("instance:node-service:attach", path, add);
    route.delete(
        "instance:node-service:detach",
        "/instances/{instance}/node-service-targets/{target}",
        detach,
    );
}

fn view(target: &Target) -> Value {
    let mut value = json!(target);
    value["protocol"] = json!("tcp");
    value
}

fn added(target: &Target, changed: bool) -> Value {
    let mut value = view(target);
    value["changed"] = json!(changed);
    value["reason_code"] = json!((!changed).then_some("instance.node_service_target_unchanged"));
    value
}

async fn list(Path(instance): Path<String>) -> ApiResult {
    let i = super::find(&instance).await?;
    Ok(data(
        targets::list(i.id)
            .await?
            .iter()
            .map(view)
            .collect::<Vec<_>>(),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Add {
    process_id: i64,
    protocol: Option<String>,
    port: Option<u16>,
    host_env_key: String,
    port_env_key: String,
}

fn invalid(code: &'static str, message: &'static str) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, code, message)
}

async fn mutable(instance: &str) -> ApiResult<db::instances::Instance> {
    let i = super::find(instance).await?;
    if i.status != db::instances::status::ACTIVE
        || instances::busy(i.id, &instances::busy_kinds()).await
    {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            "The Instance is busy.",
        ));
    }
    Ok(i)
}

fn publication(
    spec: &Map<String, Value>,
    requested: Option<u16>,
) -> ApiResult<(u16, Vec<docker::Binding>)> {
    let bindings: Vec<_> = docker::bindings(spec).collect();
    let ports: BTreeSet<_> = bindings.iter().map(|binding| binding.host_port).collect();
    if requested.is_none() && ports.len() > 1 {
        return Err(invalid(
            "instance.node_service_port_required",
            "Select one published TCP port.",
        ));
    }
    let port = requested
        .or_else(|| ports.first().copied())
        .filter(|p| ports.contains(p))
        .ok_or_else(|| {
            invalid(
                "instance.node_service_port_unpublished",
                "The Process does not publish that TCP port.",
            )
        })?;
    Ok((
        port,
        bindings
            .into_iter()
            .filter(|binding| binding.host_port == port)
            .collect(),
    ))
}

async fn endpoint(
    state: &AppState,
    instance_node: &str,
    service: &db::Node,
    port: u16,
    bindings: &[docker::Binding],
) -> ApiResult<Ipv4Addr> {
    let protected = db::firewall::protected(state, service).await?;
    if [22, 80, 443, 2375, 2376].contains(&port)
        || crate::firewall::guard(&protected, &port.to_string()).is_some()
    {
        return Err(invalid(
            "instance.node_service_port_reserved",
            "Orbit reserves this Node port.",
        ));
    }
    if instance_node == service.name {
        let address: Ipv4Addr = state
            .presence
            .is_online(instance_node)
            .then(|| state.node_states.latest(instance_node))
            .flatten()
            .and_then(|state| state.bridge_address?.parse().ok())
            .ok_or_else(|| {
                ApiError::conflict(
                    "instance.host_unavailable",
                    "The Node has no reported Instance bridge address.",
                )
            })?;
        if bindings
            .iter()
            .any(|binding| binding.host_ip == address || binding.host_ip.is_unspecified())
        {
            return Ok(address);
        }
    } else if !bindings.is_empty()
        && bindings
            .iter()
            .all(|binding| binding.host_ip.is_private() && !binding.host_ip.is_loopback())
    {
        let consumer = db::get_node(instance_node).await?;
        if let Some(lan) = crate::lan::peer(
            consumer.as_ref().and_then(|n| n.lan_ip.as_deref()),
            service.lan_ip.as_deref(),
        ) && bindings.iter().any(|binding| binding.host_ip == lan)
        {
            return Ok(lan);
        }
        if let Some(wg) = service
            .wireguard_ip
            .as_deref()
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .filter(|ip| ip.is_private())
            && bindings.iter().any(|binding| binding.host_ip == wg)
        {
            return Ok(wg);
        }
    }
    Err(invalid(
        "instance.node_service_listener_private",
        "Publish the TCP port on a reachable private Node address.",
    ))
}

async fn add(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(instance): Path<String>,
    body: Result<Json<Add>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    if body.process_id < 1 || body.port == Some(0) {
        return Err(ApiError::validation(
            "process_id",
            "Enter a positive Process ID and a port from 1 to 65535.",
        ));
    }
    if body.protocol.as_deref().is_some_and(|p| p != "tcp") {
        return Err(invalid(
            "instance.node_service_protocol_unsupported",
            "Node services use TCP.",
        ));
    }
    if body.host_env_key == body.port_env_key
        || [&body.host_env_key, &body.port_env_key]
            .iter()
            .any(|key| key.len() > 255 || !valid_env_name(key))
    {
        return Err(ApiError::validation(
            "host_env_key",
            "Enter two different environment keys of at most 255 characters.",
        ));
    }
    let (selected, changed, pending) = crate::api::transaction(async || {
        let i = mutable(&instance).await?;
        let process = processes::get_process(body.process_id)
            .await?
            .filter(|p| p.instance_id.is_none() && p.runtime == "docker")
            .ok_or_else(|| {
                invalid(
                    "instance.node_service_process_missing",
                    "Select a registered Docker Node Process.",
                )
            })?;
        let mut nodes: Vec<&str> = vec![&i.node, &process.node];
        if let Some(worker) = i.worker_node.as_deref() {
            nodes.push(worker);
        }
        require_access(&state, &caller, &Scope::Nodes(&nodes)).await?;
        if operations::processes::busy(&state, process.id)
            || db::node_removal::claimed(&process.node).await?
        {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "The Node Process is busy.",
            ));
        }
        if process.desired_state != "running" || process.status != "active" {
            return Err(invalid(
                "instance.node_service_process_stopped",
                "Start the Node Process before attaching it.",
            ));
        }
        let service = crate::api::find_node(&process.node).await?;
        let (port, bindings) = publication(&process.spec, body.port)?;
        let address = endpoint(&state, &i.node, &service, port, &bindings).await?;
        let selected = Target {
            id: 0,
            instance_id: i.id,
            process_id: process.id,
            node: service.name,
            address,
            port,
            host_env_key: body.host_env_key,
            port_env_key: body.port_env_key,
        };
        let mut retained = targets::list(i.id).await?;
        for existing in &retained {
            if *existing
                == (Target {
                    id: existing.id,
                    ..selected.clone()
                })
            {
                return Ok((existing.clone(), false, None));
            }
            if [&existing.host_env_key, &existing.port_env_key]
                .iter()
                .any(|key| **key == selected.host_env_key || **key == selected.port_env_key)
            {
                return Err(ApiError::conflict(
                    "instance.node_service_environment_conflict",
                    "Another Node service owns one of these keys.",
                ));
            }
        }
        retained.push(selected.clone());
        let runs = runs(&i);
        // The record declares the path. While a switch of the service's node to strict access is on its way, nobody knows yet whether
        // the node will admit it, so only an Operation can wait for that. The look and the write are one transaction.
        let mut consumers = std::iter::once(&i.node).chain(&i.worker_node);
        let waits = consumers.any(|node| *node != selected.node)
            && db::firewall::becomes_strict(&selected.node).await?;
        if !runs && !waits {
            return Ok((targets::insert(&selected).await?, true, None));
        }
        let change = access_change(&state, &i, &retained, Some(&selected)).await?;
        let mut input = json!({"instance_id": i.id, "process": process.id});
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let operation = operations::record(&i.node, ATTACH, input).await?;
        Ok((selected, true, Some((operation, change, runs))))
    })
    .await?;
    let Some((operation, change, runs)) = pending else {
        return Ok(data(added(&selected, changed)));
    };
    let mut selected = selected;
    let done = operations::run_and_wait(&state, operation, |state| async move {
        if runs {
            attach::run(state, change, json!({}), || async {
                selected = targets::insert(&selected).await?;
                Ok(())
            })
            .await?;
        } else {
            attach::open_added(&state, &change).await?;
            loop {
                paths::look_again(&state).await?;
                // Another switch can have been recorded, or even ended, since. The look and the write are one transaction.
                let recorded = db::transaction(async |_| {
                    if paths::is_overtaken().await? {
                        return Ok(None);
                    }
                    targets::insert(&selected).await.map(Some)
                });
                if let Some(target) = recorded.await.map_err(operations::db_err)? {
                    selected = target;
                    break;
                }
            }
        }
        Ok(added(&selected, true))
    })
    .await
    .map_err(|_| ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR))?;
    let result = done.result.ok_or_else(|| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "instance.node_service_attach_failed",
            done.error
                .unwrap_or_else(|| "The Node service attachment did not complete.".into()),
        )
    })?;
    Ok(data(result))
}

/// Whether anything of the Instance runs, or is kept to run again.
const fn runs(i: &db::instances::Instance) -> bool {
    i.container.is_some() || i.release_live.is_some()
}

/// The node's change to the services in `targets`, of which `added` is new.
async fn access_change(
    state: &AppState,
    i: &db::instances::Instance,
    targets: &[Target],
    added: Option<&Target>,
) -> ApiResult<Change> {
    let access = attach::current_access_with_services(i, &state.domain_suffix, targets).await?;
    let restore_autostart = i.has_own_seed()
        && !targets.is_empty()
        && db::instances::never_sleep_override(i.id).await? != Some(false);
    Ok(Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application: instances::application(i, &super::project_of(i).await?),
        set: Map::new(),
        forget: Vec::new(),
        access,
        restore_autostart,
        restore: Vec::new(),
        adds: added.map(attach::service_node).into_iter().collect(),
        attaches: None,
    })
}

async fn detach(
    state: Inject<AppState>,
    Path((instance, target)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let (operation, change, target) = crate::api::transaction(async || {
        let i = mutable(&instance).await?;
        let mut retained = targets::list(i.id).await?;
        let index = retained
            .iter()
            .position(|row| row.id == target)
            .ok_or_else(|| {
                ApiError::not_found("The Instance has no matching Node service target.")
            })?;
        let target = retained.remove(index);
        let change = if runs(&i) {
            Some(access_change(&state, &i, &retained, None).await?)
        } else {
            None
        };
        let mut input = json!({"instance_id": i.id, "target": target.id});
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let operation = operations::record(&i.node, DETACH, input).await?;
        Ok((operation, change, target))
    })
    .await?;
    operations::run(&state, operation.clone(), |state| async move {
        let record = move || async move { targets::delete(target.instance_id, target.id).await };
        let summary = json!({"target": view(&target), "detached": true});
        if let Some(change) = change {
            attach::run(state, change, summary, record).await
        } else {
            record().await.map_err(operations::db_err)?;
            Ok(summary)
        }
    });
    Ok(accepted(operation))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use chrono::Utc;
    use laravel::Application;
    use orbit_proto::action;

    use super::*;
    use crate::api::{
        instances::tests::{instance_on, settle},
        tests::{call, finished, state},
    };

    fn test_app() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
                action::INSTANCE_CONNECTION_ENVIRONMENT => Ok(json!({"access": {"changed": true}})),
                action::INSTANCE_DEPLOY => Ok(json!({
                    "deployed": true,
                    "commit": "89abcdef0123456789abcdef0123456789abcdef",
                    "seed": {"snapshot": "seed-89abcdef"},
                    "started": [],
                })),
                _ => panic!("unexpected action {kind}"),
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = test_app)]
    async fn a_node_service_holds_its_port_and_prevents_idle_sleep_until_detached(
        app: Application,
    ) {
        let s = state(&app).await;
        for node in ["apps", "services"] {
            db::insert_node(node, "h", &[], Utc::now()).await.unwrap();
        }
        db::access::set_address("services", Some("10.44.0.71"))
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("apps", &agent.seal_key("apps"))
            .await
            .unwrap();
        crate::presence::test_seen("apps", "0.1.0", Utc::now())
            .await
            .unwrap();
        let id = instance_on("apps", "shop", "laravel-app", db::instances::status::ACTIVE).await;
        let process = processes::insert_process(
            &processes::NewProcess {
                node: "services".into(),
                instance_id: None,
                project_process_id: None,
                name: "service".into(),
                runtime: "docker".into(),
                desired_state: "running".into(),
                spec: json!({"image": format!("service@sha256:{}", "a".repeat(64)),
                "ports": ["10.44.0.71:8080:80", "10.44.0.71:8081:81"]})
                .as_object()
                .unwrap()
                .clone(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id;
        db::sql("UPDATE processes SET status = 'active' WHERE id = ?1")
            .unwrap()
            .bind(process)
            .statement()
            .await
            .unwrap();

        let path = format!("/api/v1/instances/{id}/node-service-targets");
        let body = json!({"process_id": process, "host_env_key": "SERVICE_HOST", "port_env_key": "SERVICE_PORT"});
        let (status, response) = call(&s, Method::POST, &path, Some(body.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(
            response["error"]["code"],
            "instance.node_service_port_required"
        );
        let mut body = body;
        body["port"] = json!(8080);
        let (status, response) = call(&s, Method::POST, &path, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let target = response["data"]["id"].as_i64().unwrap();
        assert_eq!(response["data"]["address"], "10.44.0.71");
        let expected = json!([{"address": "10.44.0.71", "port": 8080}]);
        let attached = agent.runs().pop().expect("attach sent an ACL update");
        assert_eq!(attached.kind, action::INSTANCE_CONNECTION_ENVIRONMENT);
        assert_eq!(attached.params["access"]["endpoints"], expected);
        assert_eq!(attached.params["restore_autostart"], true);

        let (status, operation) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/deploy"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{operation}");
        let done = finished(&s, operation["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let deployed = agent.runs().pop().expect("deploy sent an action");
        assert_eq!(deployed.kind, action::INSTANCE_DEPLOY);
        assert_eq!(
            deployed.params["attachments"]["access"]["endpoints"],
            expected
        );
        assert_eq!(deployed.params["attachments"]["environment"], json!([]));

        let (status, replay) = call(&s, Method::POST, &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["data"]["id"], target);
        assert_eq!(replay["data"]["changed"], false);
        let (_, listed) = call(&s, Method::GET, &path, None).await;
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
        let request = orbit_proto::IdleSleepRequest {
            idle_instance_id: id.unsigned_abs(),
        };
        assert!(
            !crate::power_notices::idle_eligibility("apps", request)
                .await
                .eligible
        );
        let default_reply = crate::power_notices::default_idle_eligibility(
            "apps",
            orbit_proto::DefaultIdleSleepRequest {
                idle_default_instance_id: id.unsigned_abs(),
            },
        )
        .await;
        assert!(!default_reply.eligible);
        assert_eq!(
            default_reply.default_policy,
            Some(orbit_proto::DefaultSleepPolicy::Exempt)
        );

        let process_path = format!("/api/v1/processes/{process}");
        let (status, response) =
            call(&s, Method::POST, &format!("{process_path}/stop"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(
            response["error"]["code"],
            "process.node_service_endpoint_in_use"
        );
        let (status, response) = call(
            &s,
            Method::PATCH,
            &process_path,
            Some(json!({"ports": ["10.44.0.71:8080:81"]})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(
            response["error"]["code"],
            "process.node_service_endpoint_in_use"
        );
        let (status, response) = call(&s, Method::DELETE, &process_path, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{response}");
        assert_eq!(
            response["error"]["code"],
            "process.required_by_instance_node_service"
        );

        let (status, operation) = call(&s, Method::DELETE, &format!("{path}/{target}"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{operation}");
        assert_eq!(operation["data"]["kind"], DETACH);
        settle(&s, &operation["data"]).await;
        let operation_id = operation["data"]["id"].as_str().unwrap();
        let (_, finished) = call(
            &s,
            Method::GET,
            &format!("/api/v1/operations/{operation_id}"),
            None,
        )
        .await;
        assert_eq!(finished["data"]["status"], "succeeded", "{finished}");
        let detached = agent.runs().pop().expect("detach sent an ACL update");
        assert_eq!(detached.kind, action::INSTANCE_CONNECTION_ENVIRONMENT);
        assert_eq!(detached.params["access"]["endpoints"], json!([]));
        assert!(targets::list(id).await.unwrap().is_empty());
        assert!(
            crate::power_notices::idle_eligibility("apps", request)
                .await
                .eligible
        );
    }

    #[laravel::test(app = test_app)]
    async fn dual_lan_and_wireguard_node_service_prefers_lan_then_falls_back_to_wireguard(
        app: Application,
    ) {
        let s = state(&app).await;
        for node in ["app-prod", "dev-host", "services"] {
            db::insert_node(node, "h", &[], Utc::now()).await.unwrap();
        }
        db::access::set_address("services", Some("10.44.0.3"))
            .await
            .unwrap();
        for (node, lan) in [
            ("services", "10.0.0.6"),
            ("app-prod", "10.0.0.4"),
            ("dev-host", "192.168.6.20"),
        ] {
            db::sql("UPDATE nodes SET lan_ip = ?2 WHERE name = ?1")
                .unwrap()
                .bind(node)
                .bind(lan)
                .statement()
                .await
                .unwrap();
        }
        let agent = s.bus.agent().unwrap();
        for node in ["app-prod", "dev-host"] {
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            crate::presence::test_seen(node, "0.1.0", Utc::now())
                .await
                .unwrap();
        }
        let prod_id = instance_on(
            "app-prod",
            "mealou",
            "laravel-app",
            db::instances::status::ACTIVE,
        )
        .await;
        let dev_id = instance_on(
            "dev-host",
            "hauzer",
            "laravel-app",
            db::instances::status::ACTIVE,
        )
        .await;
        let process = processes::insert_process(
            &processes::NewProcess {
                node: "services".into(),
                instance_id: None,
                project_process_id: None,
                name: "powersync-mealou".into(),
                runtime: "docker".into(),
                desired_state: "running".into(),
                spec: json!({
                    "image": format!("powersync@sha256:{}", "b".repeat(64)),
                    "ports": ["10.0.0.6:8095:8080", "10.44.0.3:8095:8080"]
                })
                .as_object()
                .unwrap()
                .clone(),
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .id;
        db::sql("UPDATE processes SET status = 'active' WHERE id = ?1")
            .unwrap()
            .bind(process)
            .statement()
            .await
            .unwrap();

        let body = json!({
            "process_id": process,
            "port": 8095,
            "host_env_key": "POWERSYNC_HOST",
            "port_env_key": "POWERSYNC_PORT",
        });
        let (status, prod_reply) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{prod_id}/node-service-targets"),
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{prod_reply}");
        assert_eq!(prod_reply["data"]["address"], "10.0.0.6");

        let (status, dev_reply) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{dev_id}/node-service-targets"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dev_reply}");
        assert_eq!(dev_reply["data"]["address"], "10.44.0.3");
    }

    #[laravel::test(app = test_app)]
    async fn same_node_service_uses_old_state_while_online_and_refuses_while_offline(
        app: Application,
    ) {
        let s = state(&app).await;
        let now = Utc::now();
        db::insert_node("apps", "10.44.0.70", &["app-dev".into()], now)
            .await
            .unwrap();
        db::set_role("apps", "app-dev", "active", now)
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("apps", &agent.seal_key("apps"))
            .await
            .unwrap();
        crate::presence::test_seen("apps", "0.1.0", now)
            .await
            .unwrap();
        let old_at = now - chrono::TimeDelta::minutes(10);
        let bridge_state: orbit_proto::state::NodeState = serde_json::from_value(json!({
            "node": "apps",
            "observed_at": old_at,
            "roles": {},
            "tools": {},
            "settings": "s",
            "bridge_address": "10.253.4.1"
        }))
        .unwrap();
        s.node_states.record(bridge_state, old_at);

        let id = instance_on("apps", "shop", "laravel-app", db::instances::status::ACTIVE).await;
        let process = processes::insert_process(
            &processes::NewProcess {
                node: "apps".into(),
                instance_id: None,
                project_process_id: None,
                name: "local-svc".into(),
                runtime: "docker".into(),
                desired_state: "running".into(),
                spec: json!({
                    "image": format!("svc@sha256:{}", "c".repeat(64)),
                    "ports": ["10.253.4.1:8080:80"]
                })
                .as_object()
                .unwrap()
                .clone(),
            },
            now,
        )
        .await
        .unwrap()
        .id;
        db::sql("UPDATE processes SET status = 'active' WHERE id = ?1")
            .unwrap()
            .bind(process)
            .statement()
            .await
            .unwrap();

        let path = format!("/api/v1/instances/{id}/node-service-targets");
        let body = json!({
            "process_id": process,
            "port": 8080,
            "host_env_key": "SVC_HOST",
            "port_env_key": "SVC_PORT",
        });

        // Online with a >75 s old report succeeds using the reported bridge address.
        let (status, reply) = call(&s, Method::POST, &path, Some(body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(reply["data"]["address"], "10.253.4.1");

        // Offline refuses with instance.host_unavailable even with the cached report.
        crate::presence::test_seen("apps", "0.1.0", old_at)
            .await
            .unwrap();
        let (status, reply) = call(&s, Method::POST, &path, Some(body)).await;
        assert_eq!(status, StatusCode::CONFLICT, "{reply}");
        assert_eq!(reply["error"]["code"], "instance.host_unavailable");
    }
}
