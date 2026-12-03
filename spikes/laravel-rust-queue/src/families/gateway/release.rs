//! Classify the retained refusal only after the signed reads under its host lease.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{OpRow, StepRow};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const PLAN: &str = "gateway.release.r2";
pub(crate) const KIND: &str = "gateway.release";
pub(super) const HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

#[derive(PartialEq, Debug)]
enum Protocol {
    Compatible,
    Incompatible,
    Unknown,
}

fn protocol(blob: &Value) -> Protocol {
    let (Some(text), Some(size)) = (blob["text"].as_str(), blob["size"].as_u64()) else {
        return Protocol::Unknown;
    };
    if text.len() as u64 > size {
        return Protocol::Unknown;
    }
    let complete = text.len() as u64 == size;
    // A range can end halfway through a marker. Only complete lines count.
    let lines = if complete {
        text
    } else {
        text.rsplit_once('\n').map_or("", |(lines, _)| lines)
    };
    if lines.split('\n').any(|line| {
        let Some(version) = line.strip_prefix("# orbit-gateway-recovery-protocol: ") else {
            return false;
        };
        match version.as_bytes() {
            [b'4'..=b'9'] => true,
            [b'1'..=b'9', rest @ ..] => !rest.is_empty() && rest.iter().all(u8::is_ascii_digit),
            _ => false,
        }
    }) {
        Protocol::Compatible
    } else if complete {
        Protocol::Incompatible
    } else {
        Protocol::Unknown
    }
}

pub(in crate::families) fn evidence(spec: &Value, stdout: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(stdout) else {
        return false;
    };
    match spec["action"].as_str() {
        Some("git.blob.read") => {
            value["text"].is_string() && value["size"].is_u64() && value["sha256"].is_string()
        }
        Some("http.probe") => value["body"].is_string(),
        Some("incus.instance.read") => {
            matches!(value["state"].as_str(), Some("absent" | "present"))
        }
        _ => false,
    }
}

pub(in crate::families) fn refusal(row: &OpRow, steps: &[StepRow]) -> bool {
    let Ok(intent) = serde_json::from_str::<Value>(&row.input) else {
        return false;
    };
    let Some(node) = intent["retained_refusal"]["node"].as_i64() else {
        return false;
    };
    let read = |name| -> Option<Value> {
        let step = steps
            .iter()
            .find(|step| step.name == name && step.node_id == node && step.status == "done")?;
        serde_json::from_str(step.output.as_deref()?).ok()
    };
    let (Some(controller), Some(preparation)) = (read("controller"), read("preparation")) else {
        return false;
    };
    let Some(live) = intent["retained_refusal"]["live"]
        .as_str()
        .filter(|sha| sha.len() == 40 && sha.is_ascii())
    else {
        return false;
    };
    let Some(old) = intent["sha"].as_str() else {
        return false;
    };
    let Some(status) = read("public-status")
        .and_then(|http| serde_json::from_str::<Value>(http["body"].as_str()?).ok())
    else {
        return false;
    };
    let status = status.get("data").unwrap_or(&status);
    if status["status"] != "ok"
        || !matches!(status["version"].as_str(), Some(version) if version == live || version == &live[..12])
        || !read("old").is_some_and(|container| {
            container["config"]["boot.autostart"] == "false"
                && container["config"]["user.orbit.release.commit"] == old
                && container["config"]["user.orbit.release.target"] == "gateway"
                && container["config"]["user.orbit.release.role"] == "candidate"
        })
        || !read("live").is_some_and(|container| {
            container["config"]["user.orbit.release.commit"] == live
                && container["config"]["user.orbit.release.target"] == "gateway"
                && container["config"]["user.orbit.release.role"] == "candidate"
        })
    {
        return false;
    }
    let operation = row.id.to_string();
    let snapshot = format!("built-{operation}");
    let unowned = preparation["state"] == "absent"
        || (preparation["state"] == "present"
            && preparation["config"].is_object()
            && preparation["config"]["user.orbit.release.operation"] != operation
            && preparation["snapshots"]
                .as_array()
                .is_some_and(|snapshots| {
                    snapshots
                        .iter()
                        .all(|entry| entry["name"].as_str().is_some_and(|name| name != snapshot))
                }));
    unowned
        && match protocol(&controller) {
            Protocol::Incompatible => true,
            Protocol::Compatible => {
                let mut text = String::new();
                let mut identity = None;
                for (offset, name) in [
                    (0, "activation-workflow-0"),
                    (4096, "activation-workflow-4096"),
                    (8192, "activation-workflow-8192"),
                    (12288, "activation-workflow-12288"),
                ] {
                    let Some(blob) = read(name) else {
                        return false;
                    };
                    let (Some(size), Some(digest), Some(chunk)) = (
                        blob["size"].as_u64().map(|size| size as usize),
                        blob["sha256"].as_str(),
                        blob["text"].as_str(),
                    ) else {
                        return false;
                    };
                    if !(12288..=16384).contains(&size)
                        || chunk.len() != (size - offset).min(4096)
                        || identity.get_or_insert_with(|| (size, digest.to_owned()))
                            != &(size, digest.to_owned())
                    {
                        return false;
                    }
                    text.push_str(chunk);
                }
                identity.is_some_and(|(size, digest)| {
                    hex::encode(Sha256::digest(text.as_bytes())) == digest
                        && protocol(&json!({"text": text, "size": size})) == Protocol::Incompatible
                })
            }
            Protocol::Unknown => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LIVE: &str = "1111111111111111111111111111111111111111";
    const OLD: &str = "2222222222222222222222222222222222222222";

    fn row() -> OpRow {
        OpRow {
            id: 7,
            kind: KIND.into(),
            input: json!({"sha": OLD, "retained_refusal": {"node": 1, "live": LIVE}}).to_string(),
            state: None,
            status: "running".into(),
            current_step: None,
            cancel_requested_at: None,
            lock_key: None,
        }
    }

    fn step(name: &str, value: Value) -> StepRow {
        StepRow {
            id: 1,
            name: name.into(),
            node_id: 1,
            action: String::new(),
            target: "1".into(),
            after: "[]".into(),
            status: "done".into(),
            sends: 1,
            budget_ms: 4000,
            resend_ms: 4000,
            first_sent_ms: None,
            resend_at_ms: None,
            done_ms: None,
            output: Some(value.to_string()),
            error_code: None,
            first_order_expires_ms: None,
            optional: 0,
            on_failure: 0,
            success: None,
        }
    }

    fn reads(version: u8, size: usize) -> Vec<StepRow> {
        let marker = |version| format!("# orbit-gateway-recovery-protocol: {version}\n");
        let controller = marker(4);
        let mut workflow = marker(version);
        workflow.push_str(&" ".repeat(size - workflow.len()));
        let digest = hex::encode(Sha256::digest(workflow.as_bytes()));
        let container = |sha| {
            json!({"config": {
                "boot.autostart": "false", "user.orbit.release.commit": sha,
                "user.orbit.release.target": "gateway", "user.orbit.release.role": "candidate"
            }})
        };
        let mut steps = vec![
            step(
                "controller",
                json!({"text": controller, "size": controller.len()}),
            ),
            step("preparation", json!({"state": "absent"})),
            step("old", container(OLD)),
            step("live", container(LIVE)),
            step(
                "public-status",
                json!({"body": json!({"data": {"status":"ok","version":LIVE}}).to_string()}),
            ),
        ];
        for offset in [0, 4096, 8192, 12288] {
            let text = &workflow[offset.min(size)..(offset + 4096).min(size)];
            steps.push(step(
                &format!("activation-workflow-{offset}"),
                json!({"size": size, "text": text, "sha256": digest}),
            ));
        }
        steps
    }

    fn replace(steps: &mut [StepRow], name: &str, change: impl FnOnce(&mut Value)) {
        let step = steps.iter_mut().find(|step| step.name == name).unwrap();
        let mut value = serde_json::from_str(step.output.as_deref().unwrap()).unwrap();
        change(&mut value);
        step.output = Some(value.to_string());
    }

    #[test]
    fn refuses_only_an_incompatible_complete_pinned_workflow() {
        for (version, size, expected) in [
            (3, 12288, true),
            (3, 16384, true),
            (4, 13000, false),
            (3, 12287, false),
            (3, 16385, false),
        ] {
            assert_eq!(
                refusal(&row(), &reads(version, size)),
                expected,
                "{version}, {size}"
            );
        }
        let mut steps = reads(3, 13000);
        replace(&mut steps, "activation-workflow-4096", |value| {
            value["text"] = json!("short")
        });
        assert!(!refusal(&row(), &steps));

        let mut steps = reads(3, 13000);
        replace(&mut steps, "activation-workflow-4096", |value| {
            value["sha256"] = json!("wrong")
        });
        assert!(!refusal(&row(), &steps));
    }

    #[test]
    fn does_not_refuse_with_owned_preparation_or_wrong_serving_identity() {
        let mut steps = reads(3, 13000);
        for preparation in [
            json!({"state":"present","config":{"user.orbit.release.operation":"7"},"snapshots":[]}),
            json!({"state":"present","config":{},"snapshots":[{"name":"built-7"}]}),
        ] {
            replace(&mut steps, "preparation", |value| *value = preparation);
            assert!(!refusal(&row(), &steps));
        }
        for (name, field) in [
            ("old", "boot.autostart"),
            ("old", "user.orbit.release.commit"),
            ("live", "user.orbit.release.target"),
            ("live", "user.orbit.release.role"),
        ] {
            let mut steps = reads(3, 13000);
            replace(&mut steps, name, |value| {
                value["config"][field] = json!("unexpected")
            });
            assert!(!refusal(&row(), &steps));
        }
        let mut steps = reads(3, 13000);
        replace(&mut steps, "public-status", |value| {
            value["body"] = json!(json!({"status":"ok","version":OLD}).to_string())
        });
        assert!(!refusal(&row(), &steps));
    }

    #[test]
    fn exact_stock_protocol_and_range_boundary() {
        let marker = "# orbit-gateway-recovery-protocol: ";
        for (version, expected) in [
            ("4", Protocol::Compatible),
            ("10", Protocol::Compatible),
            ("3", Protocol::Incompatible),
            ("04", Protocol::Incompatible),
            ("4\r", Protocol::Incompatible),
            ("4 ", Protocol::Incompatible),
        ] {
            let text = format!("{marker}{version}");
            assert_eq!(
                protocol(&json!({"text": text, "size": text.len()})),
                expected
            );
            assert_eq!(
                protocol(&json!({"text": text, "size": text.len() + 1})),
                Protocol::Unknown
            );
        }
        let text = format!("{marker}4\ntruncated");
        assert_eq!(
            protocol(&json!({"text": text, "size": text.len() + 1})),
            Protocol::Compatible
        );
    }
}
