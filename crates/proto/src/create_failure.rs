//! What a failed `instance.create` proves about its node.

use crate::{ACTION_FAILED, ActionError};

/// The create phases before the Project's checkout whose failures can confirm a cause: nothing of the Project ran yet, so
/// a failure is the node's. A container that runs but gets or keeps no address (`address`, `pin`) confirms nothing.
const NODE_PHASES: [&str; 2] = ["container", "access"];

/// The failed step of an action whose failure site read that the node lacks the seed snapshot itself. Its code alone,
/// `instance.default_seed_unpaired`, also covers a list the node could not read.
pub const SNAPSHOT_MISSING: &str = "seed_snapshot_missing";
/// The failed step of an action whose failure site read less memory on the node than the copy's valid limit asks for. Its
/// code alone, `instance.replica_capacity`, also covers memory the node could not read, and pool space.
pub const MEMORY_INSUFFICIENT: &str = "node_memory_insufficient";

/// The codes whose failure site read a definite answer: the node lacks what the copy needs, or its Incus ended the
/// operation as failed. `incus.api_failed` is none of them: it also reports a refused request and a lost wait, whose
/// operation may still finish. Nor is a code that wraps other failures: those count only with the step their failure site
/// names for the definite case.
const CONFIRMED: [&str; 9] = [
    "incus.operation_failed",
    "incus.pool_missing",
    "incus.project_missing",
    "incus.source_missing",
    "instance.default_seed_missing",
    "instance.default_seed_moved",
    "instance.replica_invalid",
    "instance.runtime_unavailable",
    "node.offline",
];

/// The node or provisioning failure `error` confirms, if any. The failure site must have named it: as the error's code,
/// as its code and step, or as the code that leads an unclassified error's text. Text without such a code, a code
/// behind other text (a command that ran in the container), a timeout and any later phase confirm nothing.
#[must_use]
pub fn confirmed_cause(error: &ActionError) -> Option<&str> {
    let phase = error.phase();
    if matches!(
        (error.code(), phase),
        ("instance.default_seed_unpaired", Some(SNAPSHOT_MISSING))
            | ("instance.replica_capacity", Some(MEMORY_INSUFFICIENT))
    ) {
        return Some(error.code());
    }
    if phase.is_some_and(|phase| !NODE_PHASES.contains(&phase)) {
        return None;
    }
    let code = if error.code() == ACTION_FAILED {
        let text = error.message().strip_prefix(phase?)?.strip_prefix(": ")?;
        text.split_once(": ")?.0
    } else {
        error.code()
    };
    CONFIRMED.contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_code_from_the_failure_site_confirms_a_cause() {
        let plain = |phase: &str, text: &str| ActionError::from(text).in_phase(phase);
        for (error, cause) in [
            (
                ActionError::coded("instance.replica_invalid", "gone"),
                "instance.replica_invalid",
            ),
            (
                ActionError::coded("instance.runtime_unavailable", "8.5").in_phase("container"),
                "instance.runtime_unavailable",
            ),
            (
                ActionError::coded("instance.default_seed_unpaired", "gone")
                    .with_step(SNAPSHOT_MISSING),
                "instance.default_seed_unpaired",
            ),
            (
                ActionError::coded("instance.replica_capacity", "32GiB")
                    .with_step(MEMORY_INSUFFICIENT)
                    .in_phase("container"),
                "instance.replica_capacity",
            ),
            (
                plain("container", "incus.operation_failed: no space"),
                "incus.operation_failed",
            ),
        ] {
            assert_eq!(confirmed_cause(&error), Some(cause), "{error}");
        }
        for error in [
            ActionError::from("the node said no"),
            ActionError::from("incus.operation_failed: without a phase"),
            ActionError::coded("operation.timed_out", "node dev did not answer"),
            ActionError::coded(crate::rpc::CANCELLED, "stopped"),
            plain("container", "container c not found"),
            plain("container", "incus.api_failed: /1.0/instances: Error(500)"),
            plain("container", "incus.operation_timeout: still copying"),
            plain("container", "incus.operation_gone: unknown"),
            plain("container", "mkdir: incus.operation_failed: exec"),
            plain(
                "container",
                "systemd in c did not come up within 90s: offline",
            ),
            ActionError::coded("instance.default_seed_unpaired", "incus.api_failed: x"),
            ActionError::coded("instance.replica_capacity", "unknown").in_phase("container"),
            ActionError::coded("instance.replica_conflict", "other").with_step(SNAPSHOT_MISSING),
            ActionError::coded("params.steps", "bad step"),
            plain("address", "incus.operation_failed: no lease"),
            plain("pin", "incus.operation_failed: device"),
            plain("checkout", "the origin has no branch main"),
            plain("steps", "incus.operation_failed: step"),
            ActionError::coded("instance.setup_step_failed", "exit 1").in_phase("steps"),
        ] {
            assert_eq!(confirmed_cause(&error), None, "{error}");
        }
    }
}
