//! Composed Fleet wire planning and receipt correlation. Registration and durable poll scheduling are separate.
use base64::Engine as _;
use orbit_executor_core::action::Action;
use orbit_nats::{
    ids::{NodeId, Nonce},
    machine::{OrderPayload, PowerCheck},
};
use serde_json::{Value, json};

use crate::{engine::StepRow, route_engine::Step};

const GUESTS: &[&str] = &["nested-gateway", "nested-app-dev", "nested-app-prod"];
const TUNNEL: &str = "orbit-inner-fleet-tunnel.service";
const MARKER: &str = "# Managed by Orbit: the operator tunnel";
const RANGE: u64 = 32_768;
pub(super) const READY_MS: u64 = 300_000;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Invalid {
    Admission,
    Step,
    Deadline,
    Identity,
}

pub(super) struct Target<'a> {
    instance: i64,
    node: NodeId,
    project: &'a str,
    name: &'a str,
}

impl<'a> Target<'a> {
    pub(super) fn from_admission(
        input: &'a Value,
        instance: i64,
        node: i64,
    ) -> Result<Self, Invalid> {
        let project = input["project"].as_str().ok_or(Invalid::Admission)?;
        let name = input["name"].as_str().ok_or(Invalid::Admission)?;
        if instance <= 0
            || node <= 0
            || input["instance_id"] != instance
            || !input["create_operation_id"]
                .as_i64()
                .is_some_and(|id| id > 0)
            || input["plan"] != "composed"
            || name != format!("instance-{instance}")
            || !matches!(
                project,
                "default" | "orbit-instances" | "orbit-instances-nested"
            )
        {
            return Err(Invalid::Admission);
        }
        Ok(Self {
            instance,
            node: node.to_string().parse().map_err(|_| Invalid::Identity)?,
            project,
            name,
        })
    }

    pub(super) fn order(
        &self,
        id: i64,
        step: &str,
        nonce: Nonce,
        started_ms: u64,
        now_ms: u64,
        last: &Value,
    ) -> Result<OrderPayload, Invalid> {
        let left = started_ms.saturating_add(READY_MS).saturating_sub(now_ms);
        if left < 1_000 {
            return Err(Invalid::Deadline);
        }

        let (action, target, input) = self.shape(step, left, last)?;
        Ok(OrderPayload {
            action: action.to_string(),
            node: self.node.clone(),
            target: target.parse().map_err(|_| Invalid::Identity)?,
            operation: format!("{id}:{step}")
                .parse()
                .map_err(|_| Invalid::Identity)?,
            nonce,
            expires_ms: now_ms.saturating_add(8_000),
            power_check: PowerCheck::Default,
            input,
        })
    }

    fn shape(
        &self,
        step: &str,
        left: u64,
        last: &Value,
    ) -> Result<(Action, String, Value), Invalid> {
        let target = format!("{}:fleet-{}", self.node, self.instance);
        let at = json!({"instance": {"project": self.project, "name": self.name}});
        Ok(match step.split_once('-') {
            Some((kind @ ("ready" | "start"), guest)) if GUESTS.contains(&guest) => {
                let read = kind == "ready";
                let root = if self.project == "default" {
                    self.name.to_owned()
                } else {
                    format!("{}_{}", self.project, self.name)
                };
                let mut input = json!({
                    "project": "default", "socket": "/var/lib/incus/unix.socket",
                    "socket_root": format!("/var/lib/incus/containers/{root}/rootfs"),
                    "name": guest, "timeout_seconds": left.min(if read { 90_000 } else { 120_000 }) / 1_000,
                });
                let action = if read {
                    input["ready"] = json!(true);
                    Action::IncusInstanceRead
                } else {
                    input["state"] = json!("running");
                    Action::IncusInstanceEnsure
                };
                (action, format!("{target}-{guest}"), input)
            }
            _ => {
                let (action, input) = match step {
                    "link" => (
                        Action::FileRead,
                        json!({
                            "at": at, "path": format!("/etc/systemd/system/multi-user.target.wants/{TUNNEL}")
                        }),
                    ),
                    "unit" => (
                        Action::FileRead,
                        json!({
                            "at": at, "path": format!("/etc/systemd/system/{TUNNEL}"),
                            "content": {"offset": next_offset(last), "length": RANGE},
                        }),
                    ),
                    "tunnel" | "retunnel" => (
                        Action::SystemdUnitRead,
                        json!({
                            "at": at, "unit": TUNNEL, "budget_ms": left.min(15_000),
                        }),
                    ),
                    "restart" => (
                        Action::SystemdUnitRestart,
                        json!({
                            "at": at, "unit": TUNNEL, "budget_ms": left.min(300_000), "reset_failed": true,
                        }),
                    ),
                    "doctor" | "nodes" => (Action::HttpProbe, probe(step, at, left)),
                    _ => return Err(Invalid::Step),
                };
                (action, target, input)
            }
        })
    }

    pub(super) fn graph(&self) -> Result<Vec<PlannedStep>, Invalid> {
        let reads: Vec<_> = GUESTS
            .iter()
            .map(|guest| format!("ready-{guest}"))
            .collect();
        let starts: Vec<_> = GUESTS
            .iter()
            .map(|guest| format!("start-{guest}"))
            .collect();
        let mut steps = Vec::new();
        let mut add = |name: &str,
                       after: Vec<String>,
                       budget_ms: i64,
                       resend_ms: i64,
                       optional: bool|
         -> Result<(), Invalid> {
            let (node_id, action, target) = if name == "fleet" {
                (0, "instance.fleet_verdict".to_owned(), "gateway".to_owned())
            } else {
                let (action, target, _) = self.shape(name, READY_MS, &Value::Null)?;
                (
                    self.node
                        .to_string()
                        .parse()
                        .map_err(|_| Invalid::Identity)?,
                    action.to_string(),
                    target,
                )
            };
            steps.push(PlannedStep {
                spec: Step {
                    name: name.to_owned(),
                    node_id,
                    action,
                    target,
                    after,
                    budget_ms,
                    resend_ms,
                },
                optional,
            });
            Ok(())
        };
        for name in &reads {
            add(name, vec![], 420_000, 100_000, false)?;
        }
        for name in &starts {
            add(name, reads.clone(), 420_000, 130_000, false)?;
        }
        add("link", starts.clone(), 55_000, 30_000, true)?;
        add("unit", starts, 55_000, 30_000, true)?;
        add("tunnel", names(&["link", "unit"]), 420_000, 30_000, false)?;
        add("restart", names(&["tunnel"]), 420_000, 320_000, true)?;
        add("retunnel", names(&["restart"]), 420_000, 30_000, false)?;
        add(
            "doctor",
            names(&["tunnel", "restart", "retunnel"]),
            420_000,
            30_000,
            false,
        )?;
        add("nodes", names(&["doctor"]), 420_000, 30_000, false)?;
        add("fleet", names(&["nodes"]), 420_000, 5_000, false)?;
        Ok(steps)
    }
}

pub(super) struct PlannedStep {
    pub(super) spec: Step,
    pub(super) optional: bool,
}

fn names(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

fn probe(step: &str, at: Value, left: u64) -> Value {
    let mut input = json!({
        "url": format!("https://10.45.0.1/api/v1/{step}"), "budget_ms": left.min(10_000),
        "at": at, "headers": [
            {"name": "Host", "value": "gateway.orbit"},
            {"name": "Accept", "value": "application/json"},
        ], "insecure": true,
    });
    if step == "doctor" {
        input["method"] = json!("POST");
        input["body"] = json!("{}");
        input["prefix"] = json!("{\"data\":{\"healthy\":true");
        if let Some(headers) = input["headers"].as_array_mut() {
            headers.push(json!({"name": "Content-Type", "value": "application/json"}));
        }
    } else {
        input["answer"] = json!("body");
    }
    input
}

fn next_offset(read: &Value) -> u64 {
    let Some(offset) = read["content"]["offset"].as_u64() else {
        return 0;
    };
    let Some(end) = offset.checked_add(RANGE) else {
        return 0;
    };
    if read["type"] != "file"
        || read["content"]["length"] != RANGE
        || !read["size"].as_u64().is_some_and(|size| size > end)
    {
        return 0;
    }
    if marked(read) {
        return 0;
    }
    end - MARKER.len() as u64 + 1
}

pub(super) const FAILED: &str = "instance.container_fleet_resume_failed";

fn row<'a>(steps: &'a [StepRow], name: &str) -> Option<&'a StepRow> {
    steps.iter().find(|step| step.name == name)
}

pub(super) fn output(step: Option<&StepRow>) -> Value {
    step.and_then(|step| step.output.as_deref())
        .and_then(|value| serde_json::from_str(value).ok())
        .unwrap_or_default()
}

fn ran(step: Option<&StepRow>) -> bool {
    step.is_some_and(|step| step.status == "done" && step.output.as_deref() != Some("not needed"))
}

fn linked(answer: &Value) -> bool {
    answer["state"] == "present" && answer["type"] == "symlink"
}

fn marked(answer: &Value) -> bool {
    let marker = MARKER.as_bytes();
    answer["type"] == "file"
        && answer["content"]["base64"]
            .as_str()
            .and_then(|encoded| {
                base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .ok()
            })
            .is_some_and(|bytes| bytes.windows(marker.len()).any(|part| part == marker))
}

fn seeded(steps: &[StepRow]) -> bool {
    let link = row(steps, "link");
    let unit = row(steps, "unit");
    ran(link) && ran(unit) && linked(&output(link)) && marked(&output(unit))
}

fn unit_has(steps: &[StepRow], name: &str, want: &str) -> bool {
    let step = row(steps, name);
    ran(step) && output(step)["active_state"] == want
}

pub(super) fn needed(name: &str, steps: &[StepRow]) -> bool {
    if let Some(guest) = name.strip_prefix("start-") {
        return output(row(steps, &format!("ready-{guest}")))["status"] != "Running";
    }
    match name {
        "tunnel" => seeded(steps),
        "restart" => unit_has(steps, "tunnel", "failed"),
        "retunnel" => row(steps, "restart").is_some_and(|step| {
            step.status == "failed"
                && step
                    .error_code
                    .as_deref()
                    .is_some_and(|code| code.starts_with("unit."))
        }),
        "doctor" => {
            unit_has(steps, "tunnel", "active")
                || ran(row(steps, "restart"))
                || unit_has(steps, "retunnel", "active")
        }
        "nodes" => ran(row(steps, "doctor")),
        _ => true,
    }
}

pub(super) fn again_at(step: &StepRow, line: &Value, now: i64, deadline: i64) -> Option<i64> {
    let answered = line["status"] == "output";
    let answer: Value = line["stdout"]
        .as_str()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or_default();
    let code = line["code"].as_str();
    let miss = |codes: &[&str]| answered || code.is_some_and(|code| codes.contains(&code));
    let first = step.first_sent_ms.unwrap_or(now);
    let at = match step.name.as_str() {
        "unit" if answered && next_offset(&answer) > 0 => now,
        "unit" | "link"
            if miss(&["file.read_failed"])
                && !(if step.name == "link" {
                    linked(&answer)
                } else {
                    marked(&answer)
                }) =>
        {
            let next = now + 1_000;
            return (next < deadline.min(first + 30_000)).then_some(next);
        }
        "tunnel" | "retunnel"
            if miss(&["unit.read_failed", "unit.missing"])
                && !(answered
                    && matches!(answer["active_state"].as_str(), Some("active" | "failed"))) =>
        {
            now + 250
        }
        "doctor" if !answered && code == Some("http.probe_unmet") => now + 250,
        _ => return None,
    };
    (at < deadline).then_some(at)
}

pub(super) fn verdict(steps: &[StepRow], deadline: i64) -> Result<Value, String> {
    for optional in ["link", "unit", "restart"] {
        if let Some(step) = row(steps, optional).filter(|step| step.status == "failed")
            && let Some(code) = step.error_code.as_deref()
            && (["engine.", "executor.", "operation."]
                .iter()
                .any(|prefix| code.starts_with(prefix))
                || !code.contains('.'))
        {
            return Err(code.to_owned());
        }
    }
    let started: Vec<&str> = GUESTS
        .iter()
        .copied()
        .filter(|guest| ran(row(steps, &format!("start-{guest}"))))
        .collect();
    if !seeded(steps) || unit_has(steps, "retunnel", "failed") {
        return Ok(json!({"fleet": "seed_without_tunnel", "started": started}));
    }
    let nodes = row(steps, "nodes")
        .filter(|row| ran(Some(row)) && row.done_ms.is_some_and(|at| at <= deadline))
        .ok_or_else(|| FAILED.to_owned())?;
    let body: Value = output(Some(nodes))["body"]
        .as_str()
        .and_then(|line| serde_json::from_str(line).ok())
        .ok_or_else(|| FAILED.to_owned())?;
    let rows = body["data"].as_array().ok_or_else(|| FAILED.to_owned())?;
    let named = |name: &str| rows.iter().find(|node| node["name"] == name);
    if ["gateway", "app-dev", "app-prod"]
        .iter()
        .any(|role| !named(role).is_some_and(|node| node["agent"]["state"] == "online"))
        || !named("operator").is_some_and(|node| !node["wireguard_public_key"].is_null())
    {
        return Err(FAILED.to_owned());
    }
    Ok(json!({"fleet": "ready", "started": started}))
}

/// The caller checks against the reserved sends of its current poll generation only.
pub(super) fn matched<'a>(
    sent: &OrderPayload,
    from: &NodeId,
    message_id: &str,
    line: &'a Value,
) -> Option<&'a Value> {
    if from != &sent.node || line["operation"] != sent.operation.to_string() {
        return None;
    }
    let (nonce, outcome) = if line["status"] == "refused" {
        let answer = if line["reason"] == "replayed_nonce" {
            &line["first"]
        } else {
            line
        };
        (message_id.strip_prefix("refused-")?, answer)
    } else {
        (message_id, line)
    };
    (nonce.parse::<Nonce>().ok()? == sent.nonce
        && outcome["operation"] == sent.operation.to_string()
        && outcome["action"] == sent.action
        && outcome["target"] == sent.target.to_string()
        && matches!(
            outcome["status"].as_str(),
            Some("output" | "applied" | "done" | "failed" | "partial" | "refused")
        ))
    .then_some(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE: &str = "00112233445566778899aabbccddeeff";
    const OLD: &str = "ffeeddccbbaa99887766554433221100";

    fn admission() -> Value {
        json!({"instance_id": 41, "create_operation_id": 80, "plan": "composed",
            "project": "orbit-instances-nested", "name": "instance-41"})
    }

    fn wire(step: &str, last: &Value) -> OrderPayload {
        Target::from_admission(&admission(), 41, 5)
            .unwrap()
            .order(81, step, NONCE.parse().unwrap(), 1_000, 1_000, last)
            .unwrap()
    }

    #[test]
    fn fleet_orders_use_the_stock_clone_and_nested_hub() {
        let order = wire("ready-nested-app-dev", &Value::Null);
        assert_eq!(order.action, "incus.instance.read");
        assert_eq!(order.target.to_string(), "5:fleet-41-nested-app-dev");
        assert_eq!(
            order.input,
            json!({
                "project": "default", "socket": "/var/lib/incus/unix.socket",
                "socket_root": "/var/lib/incus/containers/orbit-instances-nested_instance-41/rootfs",
                "name": "nested-app-dev", "timeout_seconds": 90, "ready": true,
            })
        );
        let probe = wire("doctor", &Value::Null);
        assert_eq!(probe.target.to_string(), "5:fleet-41");
        assert_eq!(
            probe.input,
            json!({
                "url": "https://10.45.0.1/api/v1/doctor", "budget_ms": 10000,
                "at": {"instance": {"project": "orbit-instances-nested", "name": "instance-41"}},
                "method": "POST", "body": "{}", "prefix": "{\"data\":{\"healthy\":true", "insecure": true,
                "headers": [
                    {"name": "Host", "value": "gateway.orbit"},
                    {"name": "Accept", "value": "application/json"},
                    {"name": "Content-Type", "value": "application/json"},
                ],
            })
        );
    }

    #[test]
    fn a_range_overlaps_the_stock_marker_and_stops_at_the_readiness_deadline() {
        let read = json!({"type": "file", "size": RANGE + 200,
            "content": {"offset": 0, "length": RANGE, "base64": ""}});
        assert_eq!(
            wire("unit", &read).input["content"]["offset"],
            RANGE - MARKER.len() as u64 + 1
        );
        let input = admission();
        let target = Target::from_admission(&input, 41, 5).unwrap();
        assert!(matches!(
            target.order(
                81,
                "tunnel",
                NONCE.parse().unwrap(),
                1_000,
                300_001,
                &Value::Null
            ),
            Err(Invalid::Deadline)
        ));
        assert_eq!(
            target
                .order(
                    81,
                    "tunnel",
                    NONCE.parse().unwrap(),
                    1_000,
                    300_000,
                    &Value::Null
                )
                .unwrap()
                .input["budget_ms"],
            1_000
        );
    }

    #[test]
    fn old_poll_receipts_cannot_settle_a_new_generation() {
        let order = wire("tunnel", &Value::Null);
        let receipt = json!({"operation":"81:tunnel", "action":"systemd.unit.read", "target":"5:fleet-41",
            "status":"output", "stdout":"{\"active_state\":\"active\"}"});
        assert_eq!(
            matched(&order, &order.node, NONCE, &receipt),
            Some(&receipt)
        );
        assert!(matched(&order, &order.node, OLD, &receipt).is_none());
        assert!(matched(&order, &"6".parse().unwrap(), NONCE, &receipt).is_none());
        let replay = json!({"operation":"81:tunnel", "status":"refused", "reason":"replayed_nonce", "first":receipt});
        let prefix = format!("refused-{NONCE}");
        assert_eq!(
            matched(&order, &order.node, &prefix, &replay),
            Some(&replay["first"])
        );
        assert!(matched(&order, &order.node, &format!("refused-{OLD}"), &replay).is_none());
    }
}
