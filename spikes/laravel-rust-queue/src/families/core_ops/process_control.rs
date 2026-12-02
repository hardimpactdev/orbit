//! Signed systemd orders and evidence for Node-owned Process controls.
use serde_json::{Value, json};

pub const START: &str = "process.start";
pub const STOP: &str = "process.stop";
pub const RESTART: &str = "process.restart";
pub const READ_STEP: &str = "read";
const RESTART_STEP: &str = "restart";

pub fn for_kind(kind: &str) -> bool {
    matches!(kind, START | STOP | RESTART)
}

pub fn order_input(kind: &str, input: &Value) -> laravel::Result<Value> {
    let unit = input["name"].as_str().filter(|name| !name.is_empty())
        .ok_or_else(|| laravel::abort_with(422, "process.unit_missing"))?;
    let running = kind == START;
    let mut order = json!({"unit":unit,"enabled":running,"state":if running {"running"} else {"stopped"},
        "budget_ms":20_000,"strict":true});
    if !running {
        order["final_stop"] = json!(true);
    }
    Ok(order)
}

pub fn restart_input(step: &str, input: &Value, read: Option<&str>) -> laravel::Result<Value> {
    let unit = input["name"].as_str().filter(|name| !name.is_empty())
        .ok_or_else(|| laravel::abort_with(422, "process.unit_missing"))?;
    match step {
        READ_STEP => Ok(json!({"unit":unit,"budget_ms":20_000,"replay":"first"})),
        RESTART_STEP => {
            let invocation = read.and_then(read_invocation)
                .ok_or_else(|| laravel::abort_with(422, "engine.order_invalid"))?;
            Ok(json!({"unit":unit,"budget_ms":20_000,"parity":true,"enabled":true,
                "expect_invocation":invocation,"call_ms":60_000,"polls":30,"poll_ms":1_000}))
        }
        _ => Err(laravel::abort_with(422, "engine.order_invalid")),
    }
}

fn read_invocation(stdout: &str) -> Option<String> {
    let data: Value = serde_json::from_str(stdout).ok()?;
    let fields = ["active_state", "invocation_id", "load_state", "unit_file_state"];
    if data.as_object()?.len() != fields.len() || !fields.iter().all(|field| data[*field].is_string()) {
        return None;
    }
    data["invocation_id"].as_str().map(str::to_owned)
}

fn replacement_verified(stdout: &str, read: Option<&str>) -> bool {
    let Some(pinned) = read.and_then(read_invocation) else { return false };
    let Ok(data) = serde_json::from_str::<Value>(stdout) else { return false };
    data.as_object().is_some_and(|fields| fields.len() == 2)
        && data["invocation_id"].as_str().is_some_and(|id| !id.is_empty() && id != pinned)
        && matches!(data["restarted"].as_str(), Some("now" | "already" | "recovered"))
}

pub fn evidence(action: &str, stdout: &str, read: Option<&str>) -> bool {
    match action {
        "systemd.unit.read" => read_invocation(stdout).is_some(),
        "systemd.unit.restart" => replacement_verified(stdout, read),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::route_engine::Step;
    use orbit_executor_core::action::Action;

fn plan(kind: &str, node: i64, process: i64) -> Vec<Step> {
        let mut steps = if kind == RESTART {
            vec![
                Step::host(READ_STEP, node, Action::SystemdUnitRead, vec![], 60_000, 15_000),
                Step::host(RESTART_STEP, node, Action::SystemdUnitRestart, vec![READ_STEP.into()], 120_000, 15_000),
            ]
        } else {
            vec![Step::host("converge", node, Action::SystemdUnitEnsure, vec![], 120_000, 15_000)]
        };
        for step in &mut steps {
            step.target = format!("{node}:process-{process}");
        }
        steps
    }


    #[test]
    fn strict_converge_orders_keep_the_plain_final_stop() -> laravel::Result<()> {
        let intent = json!({"name":"orbit-process-1-chart-worker.service"});
        let start = order_input(START, &intent)?;
        assert_eq!(start, json!({"unit":intent["name"],"enabled":true,"state":"running","budget_ms":20000,"strict":true}));
        let stop = order_input(STOP, &intent)?;
        assert_eq!(stop, json!({"unit":intent["name"],"enabled":false,"state":"stopped","budget_ms":20000,"strict":true,"final_stop":true}));
        Ok(())
    }

    #[test]
    fn restart_pins_only_the_persisted_read_and_requires_a_replacement() -> laravel::Result<()> {
        let intent = json!({"name":"orbit-process-1-chart-worker.service"});
        let graph = plan(RESTART, 2, 1);
        assert_eq!((graph[0].name.as_str(), graph[0].budget_ms, graph[0].resend_ms), ("read", 60_000, 15_000));
        assert_eq!((graph[1].name.as_str(), graph[1].budget_ms, graph[1].resend_ms), ("restart", 120_000, 15_000));
        assert_eq!(graph[1].after, ["read"]);
        assert!(graph.iter().all(|step| step.target == "2:process-1"));

        let pin = r#"{"load_state":"loaded","active_state":"active","unit_file_state":"enabled","invocation_id":"old"}"#;
        assert_eq!(restart_input("read", &intent, None)?, json!({"unit":intent["name"],"budget_ms":20000,"replay":"first"}));
        assert!(restart_input("restart", &intent, None).is_err());
        assert_eq!(restart_input("restart", &intent, Some(pin))?, json!({"unit":intent["name"],"budget_ms":20000,
            "parity":true,"enabled":true,"expect_invocation":"old","call_ms":60000,"polls":30,"poll_ms":1000}));
        let evidence = |step: &Step, output: &str, read: Option<&str>| {
            super::evidence(&step.action, output, read)
        };
        assert!(evidence(&graph[0], pin, None));
        assert!(!evidence(&graph[0], r#"{"invocation_id":"old"}"#, None));
        for mode in ["now", "already", "recovered"] {
            let replacement = json!({"invocation_id":"new","restarted":mode}).to_string();
            assert!(evidence(&graph[1], &replacement, Some(pin)));
            assert!(!evidence(&graph[1], &replacement, None));
        }
        for invalid in [r#"{"invocation_id":"old","restarted":"now"}"#, r#"{"invocation_id":"","restarted":"now"}"#,
            r#"{"invocation_id":"new","restarted":"skipped"}"#] {
            assert!(!evidence(&graph[1], invalid, Some(pin)));
        }
        Ok(())
    }
}
