//! The facts every implementer and reviewer prompt states about its task: the `Task context:` block (platform,
//! checkout, pinned commits, what the automated check means, and the task Instance's boundaries) and, on a whole-task
//! turn, the completed subtasks whose deliverables it must keep. Gathered from records the Gateway already holds and
//! rendered by pure functions; a fact that is not known is left out, never guessed.

use std::fmt::Write as _;

use orbit_extension::HostResult;
use orbit_proto::{INSTANCE_WORKSPACE, instance_check::Commit};
use serde_json::json;

use super::store;
use crate::{
    check,
    deliverable::Deliverable,
    receipt::Finding,
    runner::{self, Runner},
    store::{self as tasks_store, Row},
    task_checks::{self, Kind, Observation},
};

/// Where Conn Server records a macOS task checkout: `/srv` maps to `/Users/Shared/srv` there.
const MACOS_WORKSPACE: &str = "/Users/Shared/srv/workspace";

/// The task Instance's checkout, as [`store::checkout`] reads it.
pub(super) struct Checkout {
    pub branch: Option<String>,
    /// The commit the task Instance started from.
    pub base: Option<Commit>,
    /// The effective web root: the Instance's, else its Project's, relative to the workspace.
    pub root: Option<String>,
    /// The macOS node and template the Instance was cloned on; `None` for a Linux Instance.
    pub runner: Option<Runner>,
}

/// What a turn compares, beyond the task's own base.
#[derive(Clone, Copy, Default)]
pub(super) struct Pins<'a> {
    /// A conflict or correction round, whose instruction names its own pinned commits.
    pub round: bool,
    /// The commit the reviewer last requested changes on in this piece of work.
    pub rejected: Option<&'a Commit>,
    /// The Gateway's check of the candidate as it settles, before its row is kept. Without it, a review turn states
    /// the kept check of the same piece of work and candidate.
    pub check: Option<&'a Observation>,
}

/// A completed subtask a whole-task turn must keep.
pub(super) struct Completed {
    pub title: String,
    pub deliverables: Option<Vec<Deliverable>>,
    pub approved: Option<Commit>,
}

/// Everything a prompt states besides its instruction and the task's own text.
#[derive(Default)]
pub(super) struct Facts {
    pub runner: Option<Runner>,
    pub branch: Option<String>,
    pub root: Option<String>,
    pub task_check: Option<String>,
    pub base: Option<Commit>,
    /// The latest approved commit of the task's other work, on a subtask turn.
    pub previous: Option<Commit>,
    /// The commit a review turn reviews.
    pub candidate: Option<Commit>,
    /// The last rejected commit and its blocking findings, on a re-review.
    pub rejected: Option<(Commit, Vec<Finding>)>,
    /// What the Gateway's check verified on the candidate, on a review turn.
    pub check: Option<Observation>,
    pub round: bool,
    pub project_instructions: Option<String>,
    /// On a whole-task turn of a task with subtasks.
    pub completed: Vec<Completed>,
}

pub(super) async fn gather(
    group: &Row,
    work: &Row,
    candidate: Option<&Commit>,
    pins: Pins<'_>,
) -> HostResult<Facts> {
    let project = tasks_store::project(group.project_id).await?;
    let checkout = store::checkout(group.id).await?;
    let approvals = store::approvals(group.id).await?;
    let previous = if work.id == group.id {
        None
    } else {
        approvals
            .iter()
            .rev()
            .find(|(other, _)| *other != work.id)
            .map(|(_, commit)| commit.clone())
    };
    let completed = if work.id == group.id {
        tasks_store::subtasks(group.id)
            .await?
            .into_iter()
            .filter(|subtask| subtask.status == "completed")
            .map(|subtask| Completed {
                approved: approvals
                    .iter()
                    .find(|(other, _)| *other == subtask.id)
                    .map(|(_, commit)| commit.clone()),
                title: subtask.title,
                deliverables: subtask.deliverables,
            })
            .collect()
    } else {
        Vec::new()
    };
    let rejected = match (candidate, pins.rejected) {
        (Some(candidate), Some(rejected)) if rejected != candidate => {
            let findings = store::review(group.id, work.id, rejected)
                .await?
                .findings()
                .to_vec();
            Some((rejected.clone(), findings))
        }
        _ => None,
    };
    let check = match (candidate, pins.check) {
        (Some(candidate), Some(live)) if live.commit == *candidate => Some(live.clone()),
        (Some(candidate), None) => task_checks::observation(group.id, work.id, candidate).await?,
        _ => None,
    };
    // A provisioned Instance keeps its platform whatever the runner configuration says now
    // (`lifecycle::provision`); only a task without one reads the configuration.
    let (runner, branch, base, root) = match checkout {
        Some(checkout) => (
            checkout.runner,
            checkout.branch,
            checkout.base,
            checkout.root,
        ),
        None => (runner::effective(group).await?, None, None, None),
    };
    Ok(Facts {
        runner,
        branch,
        root,
        task_check: check::command(group.project_id).await?,
        base,
        previous,
        candidate: candidate.cloned(),
        rejected,
        check,
        round: pins.round,
        project_instructions: project.and_then(|p| p.instructions),
        completed,
    })
}

/// The `Task context:` block.
pub(super) fn render(facts: &Facts) -> String {
    let mut out = String::from("Task context:\n");
    match &facts.runner {
        Some(runner) => {
            let _ = writeln!(
                out,
                "- Platform: macOS ({} / VMPal template {}). Workspace: {INSTANCE_WORKSPACE} (canonical path {MACOS_WORKSPACE}).",
                runner.hint_node.as_deref().unwrap_or("Mac pool"),
                runner.vm_template
            );
        }
        None => {
            let _ = writeln!(
                out,
                "- Platform: Linux (Incus). Workspace: {INSTANCE_WORKSPACE}."
            );
        }
    }
    if let Some(branch) = &facts.branch {
        let _ = writeln!(out, "- Task branch: {branch}");
    }
    if let Some(directory) = facts.root.as_deref().and_then(application) {
        let _ = writeln!(out, "- App directory: {INSTANCE_WORKSPACE}/{directory}");
    }
    if !facts.round || facts.rejected.is_some() {
        pins(&mut out, facts);
    }
    match facts.task_check.as_deref() {
        Some(command) if !command.contains('\n') => {
            let _ = writeln!(
                out,
                "- Automated check: Orbit verifies that HEAD is the delivered commit on a clean tree, then runs the Project's task_check `{command}`."
            );
        }
        Some(command) => {
            let _ = writeln!(
                out,
                "- Automated check: Orbit verifies that HEAD is the delivered commit on a clean tree, then runs the Project's task_check:"
            );
            for line in command.lines() {
                let _ = writeln!(out, "    {line}");
            }
        }
        None if facts.candidate.is_some()=>out.push_str("- Automated check: only HEAD and a clean tree are verified. No Project command is configured.\n"),
        None => out.push_str(
            "- Automated check: the Project's task_check is null, so Orbit's check verifies only that HEAD is the delivered commit on a clean tree. It does not run typed `command` deliverables: run them yourself.\n",
        ),
    }
    if let Some(candidate) = &facts.candidate {
        observations(&mut out, candidate, facts.check.as_ref());
    } else if facts.task_check.is_some() {
        out.push_str(
            "- Run targeted checks for your changes and deliverables. When fixing a Project check or CI failure, \
             reproduce and verify the failing steps locally. Do not run the full Project task_check yourself. \
             Orbit automatically runs it once on your delivered commit at handoff as the authoritative check.\n",
        );
    }
    if facts.candidate.is_none() {
        out.push_str("- Boundaries: commit locally on the task branch and never push; Orbit publishes the branch. The task Instance holds no GitHub credentials and no Gateway API token.\n");
    } else {
        out.push_str("- Read-only review. Inspect files and the supplied diff. Report missing evidence with a blocked verdict.\n");
    }
    if facts.runner.is_none() {
        out.push_str("- Network: HTTP and HTTPS leave only through the egress proxy in HTTP_PROXY and HTTPS_PROXY. There is no DNS, and sudo drops the proxy environment except for apt.\n");
    }
    out
}

/// What the Gateway's check verified on the candidate, and how the reviewer uses it.
fn observations(out: &mut String, candidate: &Commit, check: Option<&Observation>) {
    let Some(check) = check else {
        let _ = writeln!(
            out,
            "- Verified check observations: none kept for {}. Report any missing evidence.",
            candidate.as_str()
        );
        return;
    };
    let _ = writeln!(
        out,
        "- Verified check observations (from the Gateway, for delivery handoff {} of {}):",
        check.handoff,
        check.commit.as_str()
    );
    match check.kind {
        Kind::Command => out.push_str("  - Ran: the Project's task_check command.\n"),
        Kind::Verification => out.push_str(
            "  - Ran: no command. The Project's task_check is null, so only the candidate commit, its HEAD and a clean tree were verified; typed `command` deliverables were not run.\n",
        ),
    }
    let _ = write!(out, "  - Status: {}", check.status);
    if let Some(code) = check.exit_code {
        let _ = write!(out, ", exit code {code}");
    }
    out.push('\n');
    let _ = writeln!(
        out,
        "  - Summary: {}",
        crate::receipt::bounded(&check.summary)
    );
    match check.failure.as_deref() {
        Some("setup") => out.push_str(
            "  - Classification: setup failure, declared by a valid structured report; no code change fixes it.\n",
        ),
        Some(_) => out.push_str("  - Classification: check failure.\n"),
        None => {}
    }
    match (&check.report, check.kind) {
        (Some(report), _) => {
            let _ = writeln!(
                out,
                "  - Report: {}, exit code {}, {} check and {} setup failures, {} steps.",
                text(&report.status),
                report.exit_code,
                report.failures.check,
                report.failures.setup,
                report.steps.len()
            );
            for step in &report.steps {
                let _ = write!(out, "    - {} / {}: {}", step.group, step.step, text(&step.result));
                if let Some(class) = &step.failure {
                    let _ = write!(out, " ({})", text(class));
                }
                out.push('\n');
            }
        }
        (None, Kind::Command) => out.push_str(
            "  - Report: none. The command sent no structured report, so no step results or setup classification are known.\n",
        ),
        (None, Kind::Verification) => {}
    }
    match &check.output {
        Some(output) if output.lines.is_empty() => out.push_str("  - Output: empty.\n"),
        Some(output) => {
            let _ = write!(
                out,
                "  - Output (redacted tail, last {} lines",
                output.lines.len()
            );
            if output.omitted > 0 {
                let _ = write!(out, ", {} earlier lines omitted", output.omitted);
            }
            out.push_str("):\n");
            for line in &output.lines {
                let _ = writeln!(out, "    | {line}");
            }
        }
        None => out.push_str(
            "  - Output: not kept; only the review prompt sent as the check settled shows it.\n",
        ),
    }
    out.push_str(
        "  - Use these observations instead of re-running passing checks to transcribe their results. Judge the change independently. If you cannot verify a deliverable from the available evidence, submit a blocked verdict.\n",
    );
}

/// A report value as its JSON name.
fn text(value: &impl serde::Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "other".to_owned())
}

/// The application folder below the workspace, as the Gateway derives it from the effective web root: the root
/// without its last `public` segment. `None` when that is the workspace itself.
fn application(root: &str) -> Option<&str> {
    let root = root.trim_matches('/');
    let directory = match root.rsplit_once('/') {
        Some((parent, "public")) => parent,
        _ if root == "public" => "",
        _ => root,
    };
    (!directory.is_empty() && directory != ".").then_some(directory)
}

/// The commits the turn works from or compares, when they are known.
fn pins(out: &mut String, facts: &Facts) {
    match &facts.candidate {
        None => {
            if let Some(base) = &facts.base {
                let _ = writeln!(out, "- Base commit (task start): {}", base.as_str());
            }
            if let Some(previous) = &facts.previous {
                let _ = writeln!(
                    out,
                    "- Previous approved subtask commit: {}",
                    previous.as_str()
                );
            }
        }
        Some(candidate) => {
            if let Some(base) = &facts.base {
                diff(out, "Task diff", "the task's base commit", base, candidate);
            }
            if let Some(previous) = &facts.previous {
                diff(
                    out,
                    "Subtask diff",
                    "the previous approved subtask commit",
                    previous,
                    candidate,
                );
            }
            if let Some((rejected, findings)) = &facts.rejected {
                diff(
                    out,
                    "Repair diff",
                    "the rejected commit",
                    rejected,
                    candidate,
                );
                if !findings.is_empty() {
                    let _ = writeln!(out, "- Blocking findings on {}:", rejected.as_str());
                    for finding in findings {
                        let _ = writeln!(
                            out,
                            "  - [{}] {}",
                            finding.category.as_str(),
                            finding.description
                        );
                    }
                }
            }
        }
    }
}

/// A `git diff` line from `from` to `to`, or a note that `to` is `from` itself: that diff would be empty.
fn diff(out: &mut String, label: &str, what: &str, from: &Commit, to: &Commit) {
    if from == to {
        let _ = writeln!(
            out,
            "- {label}: none, the candidate is {what} {} (no new commits).",
            to.as_str()
        );
    } else {
        let _ = writeln!(out, "- {label}: git diff {} {}", from.as_str(), to.as_str());
    }
}

/// The completed subtasks of a whole-task turn, whose deliverables stay acceptance criteria.
pub(super) fn completed(subtasks: &[Completed]) -> String {
    let mut out = String::from(
        "Completed subtasks (their deliverables remain acceptance criteria for the whole task):\n",
    );
    for subtask in subtasks {
        let _ = write!(out, "- {}", subtask.title);
        if let Some(commit) = &subtask.approved {
            let _ = write!(out, " (approved commit {})", commit.as_str());
        }
        out.push('\n');
        if let Some(items) = &subtask.deliverables {
            let _ = writeln!(out, "  Deliverables: {}", json!(items));
        }
    }
    out
}
