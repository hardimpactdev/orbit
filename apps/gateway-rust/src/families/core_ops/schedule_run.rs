//! Evidence rules for a receipt-bound transient Schedule invocation.

use serde_json::Value;

use crate::{
    engine::receipt_bound::Receipt,
    families::{EngineHandler, receipt_plan},
};

pub(crate) const KIND: &str = "schedule.run";
pub(crate) const PLAN: &str = "schedule.run.r1";

pub(super) const ENGINE: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

pub(crate) fn observation(
    line: Value,
    spec: &Value,
    closing: bool,
    publication_expired: bool,
) -> Option<Receipt> {
    if line["status"] != "output" {
        return None;
    }
    let raw = line["stdout"].as_str()?;
    let value = serde_json::from_str::<Value>(raw).ok()?;
    let input = &spec["input"];
    let result = match value["state"].as_str()? {
        "boot_changed" => known_id(&value["boot_id"]) && value["boot_id"] != input["boot_id"],
        "absent" => publication_expired && value["boot_id"] == input["boot_id"],
        state => {
            if value["boot_id"] != input["boot_id"] || value["launch_id"] != input["launch_id"] {
                return None;
            }
            if state == "quiescent" {
                publication_expired
            } else if !known_id(&value["invocation_id"]) {
                false
            } else if state == "running" {
                closing
            } else {
                value["exit_monotonic_us"]
                    .as_u64()
                    .is_some_and(|time| time > 0)
                    && match state {
                        "exited" => value["exit_code"].as_u64().is_some_and(|code| code <= 255),
                        "signalled" => value["signal"]
                            .as_u64()
                            .is_some_and(|signal| (1..=64).contains(&signal)),
                        "timed_out" => true,
                        _ => false,
                    }
            }
        }
    };
    result.then(|| Receipt::Done(raw.to_owned()))
}

pub(crate) fn start_evidence(raw: &str, input: &Value) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|value| {
        if value["state"] == "boot_changed" {
            return known_id(&value["boot_id"]) && value["boot_id"] != input["boot_id"];
        }
        value["boot_id"] == input["boot_id"]
            && value["launch_id"] == input["launch_id"]
            && value["state"].as_str().is_some_and(|state| {
                matches!(
                    state,
                    "submitted"
                        | "running"
                        | "pending"
                        | "exited"
                        | "signalled"
                        | "timed_out"
                        | "quiescent"
                )
            })
    })
}

pub(crate) fn stop_evidence(raw: &str, input: &Value, invocation: Option<&str>) -> bool {
    serde_json::from_str::<Value>(raw).is_ok_and(|value| match value["state"].as_str() {
        Some("boot_changed") => known_id(&value["boot_id"]) && value["boot_id"] != input["boot_id"],
        Some("absent") => value["boot_id"] == input["boot_id"],
        Some("stopped") => {
            value["boot_id"] == input["boot_id"]
                && value["launch_id"] == input["launch_id"]
                && known_id(&value["invocation_id"])
                && value["invocation_id"].as_str() == invocation
        }
        _ => false,
    })
}

fn known_id(value: &Value) -> bool {
    value.as_str().is_some_and(|id| {
        id.len() == 32
            && !id.bytes().all(|b| b == b'0')
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_run_only_retires_a_current_invocation_or_releases_after_proved_absence() {
        let boot = "11111111111111111111111111111111";
        let launch = "22222222222222222222222222222222";
        let invocation = "33333333333333333333333333333333";
        let spec = json!({"input": {"boot_id":boot, "launch_id":launch}});
        let line = |result: Value| json!({"status":"output", "stdout": result.to_string()});
        let running = line(
            json!({"state":"running", "boot_id":boot, "launch_id":launch, "invocation_id":invocation}),
        );
        assert!(observation(running.clone(), &spec, false, false).is_none());
        assert!(observation(running, &spec, true, false).is_some());
        let absent = line(json!({"state":"absent", "boot_id":boot}));
        assert!(observation(absent.clone(), &spec, true, false).is_none());
        assert!(observation(absent, &spec, true, true).is_some());
        let wrong = line(
            json!({"state":"running", "boot_id":boot, "launch_id":invocation, "invocation_id":invocation}),
        );
        assert!(observation(wrong, &spec, true, true).is_none());
        let done = line(
            json!({"state":"exited", "boot_id":boot, "launch_id":launch, "invocation_id":invocation, "exit_monotonic_us":10, "exit_code":2}),
        );
        assert!(observation(done, &spec, false, false).is_some());
    }
}
