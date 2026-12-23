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
    deliverable::Deliverable,
    receipt::Finding,
    runner::{self, Runner},
    store::{self as tasks_store, Row},
    task_checks::{self, Kind, Observation, Output},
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
    pub task_check: bool,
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
    pub orbit: bool,
    /// On a whole-task turn of a task with subtasks.
    pub completed: Vec<Completed>,
}

pub(super) fn previous(task: i64, work: i64, approvals: &[(i64, Commit)]) -> Option<Commit> {
    approvals
        .iter()
        .rev()
        .find(|(other, _)| task != work && *other != work)
        .map(|(_, sha)| sha.clone())
}

pub(super) async fn gather(
    group: &Row,
    work: &Row,
    candidate: Option<&Commit>,
    pins: Pins<'_>,
) -> HostResult<Facts> {
    // Fetch only selectors. Neither free-form instructions nor the command cross into dispatch.
    let project = tasks_store::sql(
        "SELECT slug COLLATE BINARY = 'orbit', EXISTS (SELECT 1 FROM task_project_checks WHERE project_id = projects.id)
         FROM projects WHERE id = ?1",
    )?
    .bind(group.project_id)
    .select_one()
    .await
    .map_err(crate::database_error)?;
    let (orbit, task_check) = match project {
        Some(row) => (
            row.try_get(0).map_err(crate::database_error)?,
            row.try_get(1).map_err(crate::database_error)?,
        ),
        None => (false, false),
    };
    let checkout = store::checkout(group.id).await?;
    let approvals = store::approvals(group.id).await?;
    let previous = previous(group.id, work.id, &approvals);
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
        task_check,
        base,
        previous,
        candidate: candidate.cloned(),
        rejected,
        check,
        round: pins.round,
        orbit,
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
    if let Some(candidate) = &facts.candidate {
        observations(&mut out, candidate, facts.check.as_ref());
    }
    if facts.runner.is_none() && facts.candidate.is_none() {
        out.push_str("- Network: HTTP and HTTPS leave only through the egress proxy in HTTP_PROXY and HTTPS_PROXY. There is no DNS, and sudo drops the proxy environment except for apt.\n");
    }
    out.push('\n');
    out.push_str(&policy(facts));
    out
}

const POLICY_HEADER: &str = "Project policy v1 (sha256:";
const POLICY_LIMIT: usize = 4096;
const ORBIT: &str = "\
- On Linux use CARGO_INCREMENTAL=0 dev/cargo.sh for Rust builds and tests. Select changed-path checks with monorepo/check.py plan --paths <files>. As applicable, run contracts/check-gateway-api.sh, contracts/typescript/check.sh, python3 docs/flows/check.py and python3 -m unittest discover -s swamp/proof/runner/tests. Report nonzero test counts.\n\
- Never rerun a failed PR or merge-group check on unchanged code. Fix the root cause and commit first. Never weaken assertions, skip selected jobs or use empty commits. The only exception is one automatic retry for a clear GitHub or runner infrastructure failure before checkout completes and before any repository code runs.\n";

/// Only trusted wording belongs here. The candidate, evidence, brief and handoff are outside the digest.
fn policy(facts: &Facts) -> String {
    let mut rules = String::from(
        "\
- Work only on the checked-out task branch. Never create, rename or switch branches and never push. Orbit publishes the branch.\n\
- Keep secrets out of the checkout, commands, prompts, transcripts, logs, errors and receipts. Use synthetic values in tests. The task Instance has no GitHub credentials and no Gateway API token. Do not access Recall or Project Documents.\n",
    );
    if facts.candidate.is_some() {
        rules.push_str("- Review the pinned commit independently without editing or committing. Inspect all pages of the diff and committed files with orbit_review_read. No shell, writes or delegation. ");
        match facts.check.as_ref() {
            Some(check)
                if check.status == "passed"
                    && (check.kind == Kind::Command || !check.deliverables.is_empty()) =>
            {
                rules.push_str("Use the verified observations instead of re-running passing checks to transcribe their results. Verify uncovered deliverables against the candidate and available evidence. ");
            }
            Some(check) if check.kind == Kind::Verification => rules
                .push_str("Check the deliverables yourself because the Gateway ran no command. "),
            _ => {
                if facts.task_check {
                    rules.push_str(
                        "The Project has a task_check. Do not assume it passed on this commit. ",
                    );
                }
                rules.push_str("Identify any missing evidence. ");
            }
        }
        rules.push_str("Write a review receipt using orbit_review_receipt for the exact reviewed commit and handoff. Approve only verified work, request changes for blocking defects, or submit a blocked verdict with the missing capability, reason and required evidence.\n");
    } else {
        rules.push_str("- Orbit verifies that HEAD is the delivered commit on a clean tree. ");
        if facts.task_check {
            rules.push_str("Run targeted checks for your changes and deliverables. When fixing a Project check or CI failure, reproduce and verify the failing steps locally. Do not run the full Project task_check yourself. Orbit runs it once on your delivered commit at handoff as the authoritative check.\n");
        } else {
            rules.push_str("The Project's task_check is null. Orbit runs the current work's command deliverables after verifying the checkout. Run targeted checks before handoff.\n");
        }
        rules.push_str("- Commit locally. Write a delivery receipt with check_results and verification_summary. Omit candidate_commit so the helper reads the exact HEAD.\n");
    }
    if facts.orbit && facts.candidate.is_some() {
        rules.push_str("- Use the following Project rules to assess the implementer’s evidence. You cannot run commands.\n");
    }
    versioned(rules, if facts.orbit { ORBIT } else { "" })
}

/// The body includes its final LF. Drop the whole optional section on overflow, never part of a rule.
fn versioned(mut common: String, extra: &str) -> String {
    let header_bytes = POLICY_HEADER.len() + 64 + ")\n".len();
    if header_bytes + common.len() + extra.len() <= POLICY_LIMIT {
        common.push_str(extra);
    }
    format!("{POLICY_HEADER}{})\n{common}", super::prompt_hash(&common))
}

/// The scoped evidence is data, separate from the rules for using it.
fn observations(out: &mut String, candidate: &Commit, check: Option<&Observation>) {
    let Some(check) = check else {
        let _ = writeln!(
            out,
            "- Verified check observations: none kept for {}.",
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
        Kind::Command if !check.objective_results.is_empty() => out.push_str("  - Ran: objective commands and any configured Project check.\n"),
        Kind::Command => out.push_str("  - Ran: the Project's task_check command.\n"),
        Kind::Verification if !check.deliverables.is_empty() => out.push_str(
            "  - Verified the candidate and clean checkout. No Project check is configured.\n",
        ),
        Kind::Verification => out.push_str(
            "  - Ran: no command. Only the candidate commit, its HEAD and a clean tree were verified. Typed `command` deliverables were not run.\n",
        ),
    }
    let _ = write!(out, "  - Status: {}", check.status);
    if let Some(code) = check.exit_code {
        let _ = write!(out, ", exit code {code}");
    }
    out.push('\n');
    let summary = orbit_redact::redact_credentials(&check.summary);
    let _ = writeln!(out, "  - Summary: {}", crate::receipt::bounded(&summary));
    match check.failure.as_deref() {
        Some("setup") => out.push_str(
            "  - Classification: setup failure, declared by a valid structured report; no code change fixes it.\n",
        ),
        Some(_) => out.push_str("  - Classification: check failure.\n"),
        None => {}
    }
    if check.report.is_none() && check.kind == Kind::Command {
        out.push_str("  - Report: none. The command sent no structured report, so no step results or setup classification are known.\n");
    }
    evidence(out, check);
}

/// Reviewers and repair turns see the same bounded diagnostics, outside the policy.
pub(super) fn evidence(out: &mut String, check: &Observation) {
    use orbit_proto::instance_check::CommandStatus;
    for result in &check.objective_results {
        let _ = writeln!(
            out,
            "  - Objective {}: {}, exit code {}, {:.3} seconds.",
            result.id,
            text(&result.status),
            result.exit_code,
            result.seconds
        );
        for line in Output::of(&result.output).lines {
            let _ = writeln!(out, "    | {line}");
        }
    }
    if let Some(report) = &check.report {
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
            let _ = write!(
                out,
                "    - {} / {}: {}",
                step.group,
                step.step,
                text(&step.result)
            );
            if let Some(class) = &step.failure {
                let _ = write!(out, " ({})", text(class));
            }
            out.push('\n');
        }
    }
    if check.kind == Kind::Command
        || check.deliverables.is_empty()
        || check
            .output
            .as_ref()
            .is_some_and(|output| !output.lines.is_empty())
    {
        output_tail(out, check.output.as_ref());
    }
    for (record, output) in &check.deliverables {
        let status = match record.status {
            CommandStatus::Covered => "covered by the Project check",
            CommandStatus::NotRun => "not run",
            CommandStatus::Passed => "passed",
            CommandStatus::Failed => "failed",
        };
        let _ = write!(
            out,
            "  - Verified command deliverable {}: {status}",
            record.id
        );
        if let Some(code) = record.exit_code {
            let _ = write!(out, ", exit code {code}");
        }
        let _ = writeln!(
            out,
            ", {:.2} seconds. Command: {}",
            record.seconds,
            json!(record.command)
        );
        if matches!(record.status, CommandStatus::Passed | CommandStatus::Failed) {
            output_tail(out, output.as_ref());
        }
    }
}

fn output_tail(out: &mut String, output: Option<&Output>) {
    match output {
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
            "  - Output: not kept; only the prompt queued as the check settled shows it.\n",
        ),
    }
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
    let Some(candidate) = &facts.candidate else {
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
        return;
    };
    let rejected = facts.rejected.as_ref().map(|(sha, _)| sha);
    for (label, from, source) in [
        ("Task", facts.base.as_ref(), "the task's base commit"),
        (
            "Subtask",
            facts.previous.as_ref(),
            "the previous approved subtask commit",
        ),
        ("Repair", rejected, "the rejected commit"),
    ] {
        let Some(from) = from else { continue };
        let sha = from.as_str();
        if from == candidate {
            let _ = writeln!(
                out,
                "- {label} diff: none, the candidate is {source} {sha} (no new commits)."
            );
        } else {
            let _ = writeln!(out, "- {label} diff: {sha}..{}", candidate.as_str());
        }
    }
    if let Some((sha, findings)) = &facts.rejected
        && !findings.is_empty()
    {
        let _ = writeln!(out, "- Blocking findings on {}:", sha.as_str());
        for line in super::findings_list(findings).lines() {
            let _ = writeln!(out, "  {line}");
        }
    }
}

/// Show the same ordered criteria to both roles, with distinct reporting instructions.
pub(super) fn objectives(
    items: &[orbit_hub_operations::task::TaskObjective],
    candidate: Option<&Commit>,
) -> String {
    let role = if candidate.is_some() {
        "Independently assess each criterion on the checked candidate. Ignore checked flags as proof. Approval requires your own evidence for every ID. For blocked or changes_requested, report only what you could assess."
    } else {
        "Deliver all objectives together. Report your progress and evidence for every ID in the delivery receipt."
    };
    format!(
        "Objectives in position order:\n{}\n{role} Use objective_evidence as an array of objects with id and nonblank evidence, one per ID. Orbit runs objective commands on each candidate check. Never claim an unrun command passed.\n",
        json!(items)
    )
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

#[test]
fn dispatch_policy_drops_an_oversized_section_without_splitting_a_rule() {
    let common = policy(&Facts::default());
    let body = common.split_once('\n').unwrap().1;
    let extra = "🌐".repeat(POLICY_LIMIT / 4);
    assert_eq!(versioned(body.to_owned(), &extra), common);
    assert!(common.len() < POLICY_LIMIT && common.ends_with("exact HEAD.\n"));
}
