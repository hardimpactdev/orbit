//! Evaluate one admitted Doctor role report from PHP's captured observations.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::firewall_ingress::PhpIngress;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    node: Node,
    agent: Agent,
    roles: Vec<Role>,
    units: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    id: i64,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agent {
    state: AgentState,
    since: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AgentState {
    Online,
    Unknown,
    Offline,
    NotSeen,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Role {
    id: i64,
    role: String,
    status: Lifecycle,
    services: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lifecycle {
    Active,
    Provisioning,
    Removing,
    Failed,
}

impl Lifecycle {
    fn inactive(&self) -> Option<&'static str> {
        match self {
            Self::Active => None,
            Self::Provisioning => Some("provisioning"),
            Self::Removing => Some("removing"),
            Self::Failed => Some("failed"),
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Answer<'a> {
    Report {
        checked: usize,
        findings: Vec<Finding<'a>>,
    },
    InvalidRequest,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Finding<'a> {
    LifecycleNotActive {
        role_id: i64,
        role: &'a str,
        observed: &'static str,
    },
    ServicesInactive {
        role_id: i64,
        role: &'a str,
        observed: String,
    },
    InspectionFailed,
}

impl Observation {
    fn evaluate(&self) -> Answer<'_> {
        if self.node.id <= 0
            || self.node.name.is_empty()
            || matches!(self.agent.state, AgentState::Offline) != self.agent.since.is_some()
            || self.roles.iter().any(|role| {
                role.id <= 0
                    || role.role.is_empty()
                    || role.role == "gateway"
                    || (role.status.inactive().is_some() && !role.services.is_empty())
            })
            || self
                .roles
                .windows(2)
                .any(|roles| roles[0].id >= roles[1].id)
        {
            return Answer::InvalidRequest;
        }

        let mut findings = Vec::new();
        for role in &self.roles {
            if let Some(observed) = role.status.inactive() {
                findings.push(Finding::LifecycleNotActive {
                    role_id: role.id,
                    role: &role.role,
                    observed,
                });
            }
        }

        let mut checked = 0;
        let mut missing = false;
        for role in &self.roles {
            for service in &role.services {
                checked += 1;
                let name = format!("{service}.service");
                let unit = self.units.iter().find_map(|value| {
                    if value.get("runtime")?.as_str()? != "systemd"
                        || value.get("name")?.as_str()? != name
                    {
                        return None;
                    }
                    let state = value.get("state")?.as_str()?;
                    let load = value.get("load").and_then(Value::as_str);
                    Some((state, load))
                });
                match unit {
                    Some(("active", _)) => {}
                    Some((state, load)) => {
                        let load = load.unwrap_or(if state == "not-found" {
                            "not-found"
                        } else {
                            "loaded"
                        });
                        findings.push(Finding::ServicesInactive {
                            role_id: role.id,
                            role: &role.role,
                            observed: format!("{name}: {load}/{state}"),
                        });
                    }
                    None if !missing => {
                        missing = true;
                        findings.push(Finding::InspectionFailed);
                    }
                    None => {}
                }
            }
        }
        Answer::Report { checked, findings }
    }
}

pub async fn from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    observation: Result<Json<Observation>, JsonRejection>,
) -> Response {
    let Some(request_id) = headers
        .get("x-orbit-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| uuid::Uuid::parse_str(value).is_ok())
    else {
        return (StatusCode::BAD_REQUEST, Json(Answer::InvalidRequest)).into_response();
    };
    let answer = match &observation {
        Ok(Json(observation)) => observation.evaluate(),
        Err(_) => Answer::InvalidRequest,
    };
    let status = match answer {
        Answer::Report { .. } => StatusCode::OK,
        Answer::InvalidRequest => StatusCode::BAD_REQUEST,
    };
    if std::env::var_os("SPIKE_TRACE_DOCTOR_ROLE").is_some() {
        eprintln!("doctor-private-response {request_id} {}", status.as_u16());
    }
    (status, Json(answer)).into_response()
}
