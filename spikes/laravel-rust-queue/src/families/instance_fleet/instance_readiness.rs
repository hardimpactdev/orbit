//! Composed Fleet wire planning and receipt correlation. Registration and durable poll scheduling are separate.
use base64::Engine as _;
use orbit_executor_core::action::Action;
use orbit_nats::{
    ids::{NodeId, Nonce},
    machine::{OrderPayload, PowerCheck},
};
use serde_json::{Value, json};

const GUESTS: &[&str] = &["nested-gateway", "nested-app-dev", "nested-app-prod"];
const TUNNEL: &str = "orbit-inner-fleet-tunnel.service";
const MARKER: &str = "# Managed by Orbit: the operator tunnel";
const RANGE: u64 = 32_768;
const READY_MS: u64 = 300_000;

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

        let target = format!("{}:fleet-{}", self.node, self.instance);
        let at = json!({"instance": {"project": self.project, "name": self.name}});
        let (action, target, input) = match step.split_once('-') {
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
        };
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
    let marker = MARKER.as_bytes();
    if read["content"]["base64"]
        .as_str()
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()
        })
        .is_some_and(|bytes| bytes.windows(marker.len()).any(|window| window == marker))
    {
        return 0;
    }
    end - marker.len() as u64 + 1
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
        if line["reason"] != "replayed_nonce" {
            return None;
        }
        (message_id.strip_prefix("refused-")?, &line["first"])
    } else {
        (message_id, line)
    };
    (nonce.parse::<Nonce>().ok()? == sent.nonce
        && outcome["operation"] == sent.operation.to_string()
        && outcome["action"] == sent.action
        && outcome["target"] == sent.target.to_string()
        && matches!(
            outcome["status"].as_str(),
            Some("output" | "applied" | "done" | "failed")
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
