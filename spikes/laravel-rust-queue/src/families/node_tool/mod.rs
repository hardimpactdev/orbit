use laravel::routing::Routing;
use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::Value;

use crate::route_engine::Step;

mod update;
mod worker_known_hosts;

// Both commands enter through PHP. The public route cannot establish either
// approved ownership boundary on its own.
pub(super) fn register(_routing: &mut Routing) {}

fn steps(node: i64, write: &str, read: &str) -> [Step; 2] {
    [
        Step::host(write, node, Action::FileEnsure, vec![], 60_000, 10_000),
        Step::host(read, node, Action::FileRead, vec![write.into()], 60_000, 10_000),
    ]
}

fn matches_step(actual: &Step, expected: &Step) -> bool {
    actual.name == expected.name
        && actual.node_id == expected.node_id
        && actual.target == expected.target
        && actual.action == expected.action
        && actual.after == expected.after
}

fn verified(write: &Outcome, read: &Outcome, expected: Value) -> bool {
    matches!(write, Outcome::Applied { .. })
        && matches!(read, Outcome::Output { stdout }
            if serde_json::from_str::<Value>(stdout).is_ok_and(|value| value == expected))
}
