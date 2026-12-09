//! An Instance's explicit dependencies on standalone Docker Processes owned by a Node.

use std::{collections::BTreeSet, net::Ipv4Addr};

use axum::{
    Extension, Json,
    extract::{Path, rejection::JsonRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    access::{Caller, Scope},
    api::{
        ApiError, ApiResult, accepted, data, processes::docker,
        projects::processes::valid_env_name, require_access,
    },
    db::{
        self,
        node_services::{self as targets, Target},
        processes::{self, Process},
    },
    operations::{
        self,
        attach::{self, Change},
        instances,
    },
};

pub(crate) const DETACH: &str = "instance.node_service_detach";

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
    let protected = db::firewall::protected(service, state.firewall_ports).await?;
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
            .node_states
            .fresh(instance_node, Utc::now())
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
    } else if let [binding] = bindings {
        if service
            .wireguard_ip
            .as_deref()
            .and_then(|ip| ip.parse().ok())
            == Some(binding.host_ip)
            && binding.host_ip.is_private()
        {
            return Ok(binding.host_ip);
        }
        let consumer = db::get_node(instance_node).await?;
        if crate::lan::peer(
            consumer.as_ref().and_then(|n| n.lan_ip.as_deref()),
            service.lan_ip.as_deref(),
        ) == Some(binding.host_ip)
        {
            return Ok(binding.host_ip);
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
    let result = crate::api::transaction(async || {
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
        require_access(&state, &caller, &Scope::Nodes(&[&i.node, &process.node])).await?;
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
        let service = crate::api::nodes::find_node(&process.node).await?;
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
        for existing in targets::list(i.id).await? {
            if existing
                == (Target {
                    id: existing.id,
                    ..selected.clone()
                })
            {
                let mut value = view(&existing);
                value["changed"] = json!(false);
                value["reason_code"] = json!("instance.node_service_target_unchanged");
                return Ok(value);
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
        let mut value = view(&targets::insert(&selected).await?);
        value["changed"] = json!(true);
        value["reason_code"] = Value::Null;
        Ok(value)
    })
    .await?;
    Ok(data(result))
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
        let change = if i.container.is_some() || i.release_live.is_some() {
            let access =
                attach::current_access_with_services(&i, &state.domain_suffix, &retained).await?;
            Some(Change {
                instance_id: i.id,
                node: i.node.clone(),
                production: i.is_production(),
                application: instances::application(&i, &super::project_of(&i).await?),
                set: Map::new(),
                forget: Vec::new(),
                access,
            })
        } else {
            None
        };
        let operation = operations::record(
            &i.node,
            DETACH,
            json!({"instance_id": i.id, "target": target.id}),
        )
        .await?;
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

/// Blocks withdrawal or a TCP publication change while an Instance still requires the port.
pub(crate) async fn guard_process(
    process: &Process,
    candidate: Option<&Map<String, Value>>,
    destroy: bool,
) -> ApiResult<()> {
    for port in targets::required_ports(process.id).await? {
        let on_port = |spec: &Map<String, Value>| {
            docker::bindings(spec)
                .filter(|binding| binding.host_port == port)
                .collect::<BTreeSet<_>>()
        };
        if candidate.is_some_and(|spec| on_port(&process.spec) == on_port(spec)) {
            continue;
        }
        let code = if destroy {
            "process.required_by_instance_node_service"
        } else {
            "process.node_service_endpoint_in_use"
        };
        return Err(ApiError::conflict(
            code,
            "Detach the dependent Instance Node services before withdrawing their TCP publication.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use laravel::Application;

    use super::*;
    use crate::api::{
        instances::tests::{instance_on, settle},
        tests::{call, state},
    };

    fn test_app() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                assert_eq!(kind, orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT);
                assert_eq!(params["access"]["endpoints"], json!([]));
                Ok(json!({"access": {"changed": true}}))
            });
            state.bus = std::sync::Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = test_app)]
    async fn a_powersync_target_holds_its_port_and_prevents_idle_sleep_until_detached(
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
                name: "powersync".into(),
                runtime: "docker".into(),
                desired_state: "running".into(),
                spec: json!({"image": format!("powersync@sha256:{}", "a".repeat(64)),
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
        let body = json!({"process_id": process, "host_env_key": "POWERSYNC_HOST", "port_env_key": "POWERSYNC_PORT"});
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
        let (status, replay) = call(&s, Method::POST, &path, Some(body)).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["data"]["id"], target);
        assert_eq!(replay["data"]["changed"], false);
        let (_, listed) = call(&s, Method::GET, &path, None).await;
        assert_eq!(listed["data"].as_array().unwrap().len(), 1);
        let subject = orbit_proto::subject::power(&s.subject_prefix, "apps");
        let request = orbit_proto::IdleSleepRequest {
            idle_instance_id: id.unsigned_abs(),
        };
        assert!(
            !crate::power_notices::idle_eligibility(&s, &subject, request)
                .await
                .eligible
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
        assert!(targets::list(id).await.unwrap().is_empty());
        assert!(
            crate::power_notices::idle_eligibility(&s, &subject, request)
                .await
                .eligible
        );
    }
}
