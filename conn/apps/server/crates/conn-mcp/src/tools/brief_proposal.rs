//! `propose_orbit_task_brief`: an Orbit task brief an agent proposes in its thread, before any Hub task exists.
//!
//! The tool only checks the proposal against the shared contract (`conn_contract::brief_proposal`) and returns it
//! under `orbitTaskBriefProposal`, with the readiness Hub's todo rules give it. It takes no call context on purpose:
//! it reads no engine state and holds no Hub client, so it sends no Hub request, makes no task id or task link,
//! changes no board, and runs none of the proposed commands. Clients show the result as a proposal card, never as
//! the `orbitTask` card of a created task. Submitting a proposal to Hub's Backlog is a separate, later step.

use conn_contract::brief_proposal::{ORBIT_TASK_BRIEF_PROPOSAL_KEY, OrbitTaskBriefProposal};
use serde_json::{Value, json};

use super::{Args, ToolResult, fail};

pub(super) fn propose(args: &Args) -> ToolResult {
    let proposal = OrbitTaskBriefProposal::parse(&Value::Object(args.clone()))
        .map_err(|refusal| fail("invalid_request", refusal.to_string()))?;
    let message = if proposal.readiness.ready {
        "Proposal shown in this thread. Nothing was created in Hub; it is ready for todo once submitted.".to_owned()
    } else {
        format!(
            "Proposal shown in this thread. Nothing was created in Hub. Not ready for todo yet: {} issue(s) in `readiness.issues`.",
            proposal.readiness.issues.len()
        )
    };
    Ok(json!({
        ORBIT_TASK_BRIEF_PROPOSAL_KEY: proposal.to_value(),
        "message": message,
    }))
}
