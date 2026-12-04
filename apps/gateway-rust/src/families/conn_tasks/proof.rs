//! Internal stdio evaluators. The PHP caller binds the evaluator at admission and
//! checks the returned identity before applying the existing terminal transition.

use std::process::ExitCode;

#[path = "proof_command_report.rs"]
mod proof_command_report;
#[path = "proof_equal_base.rs"]
mod proof_equal_base;
#[path = "proof_verify_report.rs"]
mod proof_verify_report;

/// Dispatch before application boot. These evaluators do not open the Gateway
/// database, access the source repository or execute proof cases.
pub(crate) fn dispatch(command: &str) -> Option<ExitCode> {
    let evaluate = match command {
        "proof:verify-report" => proof_verify_report::from_stdio,
        "proof:command-report" => proof_command_report::from_stdio,
        "proof:equal-base" => proof_equal_base::from_stdio,
        _ => return None,
    };
    Some(evaluate())
}
