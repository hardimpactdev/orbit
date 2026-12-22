//! The `Task context:` block, the interactive receipt reminder, and the subtask deliverables of whole-task rounds.

use laravel::Application;

use super::context::{self, Facts};
use super::tests::{app, project};
use super::*;
use crate::deliverable::Deliverable;

const BASE: &str = "1111111111111111111111111111111111111111";
const FIRST: &str = "2222222222222222222222222222222222222222";
const REJECTED: &str = "3333333333333333333333333333333333333333";
const CANDIDATE: &str = "4444444444444444444444444444444444444444";

fn commit(sha: &str) -> Commit {
    Commit::parse(sha).unwrap()
}

fn pending_prompt(workflow: &Workflow) -> &str {
    match &workflow.step {
        Step::Agent(ActiveAgent {
            turn:
                Turn::Pending {
                    prompt: Some(prompt),
                    ..
                },
            ..
        }) => prompt,
        _ => panic!("expected a pending turn"),
    }
}

async fn task(
    parent: Option<(i64, i64)>,
    title: &str,
    deliverables: Option<&[Deliverable]>,
) -> Row {
    let id = tasks_store::insert(
        &tasks_store::New {
            project_id: 1,
            parent,
            title,
            brief: "Brief",
            status: if parent.is_some() { "todo" } else { "running" },
            deliverables,
            issue: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    tasks::find(id).await.unwrap()
}

/// Binds `task` to a task Instance on `task-<id>`, started from [`BASE`].
async fn instance(task: i64) {
    tasks_store::sql(
        "INSERT INTO instances (id, project_id, branch, root, starting_commit) VALUES (?1, 1, ?2, NULL, ?3)",
    )
    .unwrap()
    .bind(task + 100)
    .bind(format!("task-{task}"))
    .bind(BASE)
    .statement()
    .await
    .unwrap();
    tasks_store::reserve_instance(task, &format!("task-{task}"))
        .await
        .unwrap();
    tasks_store::sql("UPDATE task_instances SET instance_id = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .bind(task + 100)
        .statement()
        .await
        .unwrap();
}

async fn review(task: i64, work: i64, receipt: Value) {
    let receipt: Review = serde_json::from_value(receipt).unwrap();
    let agent = store::agent_for(task, work, Role::Reviewer, AgentScope::PerSubtask)
        .await
        .unwrap();
    store::handoff(task, work, agent, "run", Receipt::Review(&receipt))
        .await
        .unwrap();
}

fn approved(sha: &str) -> Value {
    json!({"verdict": "approved", "commit": sha, "blocking_findings": [], "title": "T", "body": "B"})
}

fn command() -> Deliverable {
    Deliverable::Command {
        id: "tests".into(),
        description: "The tests pass".into(),
        command: "cargo test".into(),
        directory: ".".into(),
        fails_on_base: None,
        paths: None,
    }
}

#[test]
fn the_context_names_platform_check_and_boundaries() {
    let linux = context::render(&Facts {
        branch: Some("task-7".into()),
        base: Some(commit(BASE)),
        ..Facts::default()
    });
    for expected in [
        "Task context:\n",
        "Platform: Linux (Incus). Workspace: /srv/workspace.",
        "Task branch: task-7",
        &format!("Base commit (task start): {BASE}"),
        "task_check is null, so Orbit's check verifies only that HEAD is the delivered commit on a clean tree. It does not run typed `command` deliverables",
        "never push; Orbit publishes the branch",
        "no GitHub credentials and no Gateway API token",
        "There is no DNS, and sudo drops the proxy environment except for apt.",
    ] {
        assert!(linux.contains(expected), "{expected}\n{linux}");
    }
    assert!(!linux.contains("App directory"), "{linux}");

    let macos = context::render(&Facts {
        runner: Some(crate::runner::Runner {
            hint_node: Some("nick-vm".into()),
            vm_template: "macos-dev".into(),
        }),
        root: Some("apps/web/public".into()),
        task_check: Some("swift test".into()),
        ..Facts::default()
    });
    for expected in [
        "Platform: macOS (nick-vm / VMPal template macos-dev).",
        "canonical path /Users/Shared/srv/workspace",
        "App directory: /srv/workspace/apps/web",
        "runs the Project's task_check `swift test`",
    ] {
        assert!(macos.contains(expected), "{expected}\n{macos}");
    }
    // Unknown facts are left out, and only Linux names the egress proxy.
    for absent in ["Task branch", "Base commit", "is null", "DNS"] {
        assert!(!macos.contains(absent), "{absent}\n{macos}");
    }
}

#[laravel::test(app = app)]
async fn the_implementer_prompt_carries_the_context_and_one_receipt_reminder(_app: Application) {
    project().await;
    let group = task(None, "Work", None).await;
    instance(group.id).await;

    let automated = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Implement the requested work.",
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&automated);
    assert!(prompt.contains("Task context:"), "{prompt}");
    assert!(
        prompt.contains(&format!("Task branch: task-{}", group.id)),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("Base commit (task start): {BASE}")),
        "{prompt}"
    );
    assert!(prompt.contains("task_check is null"), "{prompt}");
    assert!(prompt.contains("run them yourself"), "{prompt}");
    assert!(!prompt.contains("Do not run the full"), "{prompt}");

    check::set_command(1, &json!("cargo test")).await.unwrap();
    let interactive = queue(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        INTERACTIVE_START_INSTRUCTION,
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&interactive);
    assert_eq!(prompt.matches("Write your receipt").count(), 1, "{prompt}");
    // The handoff ID and the receipt command are added as the turn is dispatched, under its request ID.
    assert!(!prompt.contains("orbit-receipt"), "{prompt}");
    for expected in [
        "task_check `cargo test`",
        "Run targeted checks for your changes and deliverables",
        "Do not run the full Project task_check yourself",
        "once on your delivered commit at handoff as the authoritative check",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
}

#[test]
fn multiline_checks_give_local_verification_instructions_only_to_implementers() {
    let mut facts = Facts {
        task_check: Some("cargo fmt --check\ncargo test".into()),
        ..Facts::default()
    };
    let prompt = context::render(&facts);
    for expected in [
        "    cargo fmt --check\n    cargo test\n",
        "Do not run the full Project task_check",
        "reproduce and verify the failing steps locally",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }

    facts.candidate = Some(commit(CANDIDATE));
    let review = context::render(&facts);
    assert!(!review.contains("Do not run the full"), "{review}");
}

#[laravel::test(app = app)]
async fn review_prompts_pin_the_task_subtask_and_repair_diffs(_app: Application) {
    project().await;
    let group = task(None, "Work", None).await;
    let first = task(Some((group.id, 1)), "First", None).await;
    let second = task(Some((group.id, 2)), "Second", None).await;
    instance(group.id).await;
    review(group.id, first.id, approved(FIRST)).await;

    let first_review = queue(
        &group,
        &second,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(commit(CANDIDATE)),
        "Review.",
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&first_review);
    assert!(
        prompt.contains(&format!("Task diff: {BASE}..{CANDIDATE}")),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("Subtask diff: {FIRST}..{CANDIDATE}")),
        "{prompt}"
    );
    assert!(!prompt.contains("Repair diff"), "{prompt}");
    assert!(!prompt.contains("git diff"), "{prompt}");
    assert!(prompt.contains("orbit_review_read"), "{prompt}");

    review(
        group.id,
        second.id,
        json!({
            "verdict": "changes_requested",
            "commit": REJECTED,
            "blocking_findings": [{"category": "regression", "description": "Empty carts crash."}],
        }),
    )
    .await;
    let rejected = commit(REJECTED);
    let rereview = queue_with(
        &group,
        &second,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(commit(CANDIDATE)),
        "Review.",
        None,
        context::Pins {
            round: false,
            rejected: Some(&rejected),
            check: None,
        },
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&rereview);
    assert!(
        prompt.contains(&format!("Repair diff: {REJECTED}..{CANDIDATE}")),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!(
            "Blocking findings on {REJECTED}:\n  - [regression] Empty carts crash."
        )),
        "{prompt}"
    );

    // The next subtask's implementer starts from the latest approval.
    let implementer = queue(
        &group,
        &second,
        TaskOrchestration::default(),
        Role::Implementer,
        None,
        "Implement.",
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&implementer);
    assert!(
        prompt.contains(&format!("Previous approved subtask commit: {FIRST}")),
        "{prompt}"
    );
}

#[laravel::test(app = app)]
async fn a_whole_task_round_keeps_the_completed_subtasks_deliverables(_app: Application) {
    project().await;
    let group = task(None, "Work", None).await;
    let items = [command()];
    let first = task(Some((group.id, 1)), "Add the tests", Some(&items)).await;
    let pending = task(Some((group.id, 2)), "Not done", None).await;
    instance(group.id).await;
    store::progress(first.id, first.id, TaskStatus::Completed)
        .await
        .unwrap();
    review(group.id, first.id, approved(FIRST)).await;

    let round = queue_with(
        &group,
        &group,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(commit(CANDIDATE)),
        "Review the merge.",
        None,
        context::Pins {
            round: true,
            rejected: None,
            check: None,
        },
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&round);
    assert!(prompt.contains("Completed subtasks"), "{prompt}");
    assert!(
        prompt.contains(&format!("- Add the tests (approved commit {FIRST})")),
        "{prompt}"
    );
    assert!(prompt.contains("\"command\":\"cargo test\""), "{prompt}");
    assert!(!prompt.contains(&pending.title), "{prompt}");
    // The round's instruction names its own commits.
    assert!(!prompt.contains("git diff"), "{prompt}");
    assert!(prompt.contains("Task context:"), "{prompt}");
}

/// The platform of a provisioned task Instance, read from its context: a runner configured or removed later does not
/// change it.
#[laravel::test(app = app)]
async fn a_provisioned_instance_keeps_its_platform_when_the_runner_changes(_app: Application) {
    project().await;
    let platform = |prompt: String| {
        prompt
            .lines()
            .find(|line| line.starts_with("- Platform:"))
            .unwrap()
            .to_owned()
    };
    let context = |group: Row| async move {
        let facts = context::gather(&group, &group, None, context::Pins::default())
            .await
            .unwrap();
        context::render(&facts)
    };

    // A Linux Instance stays Linux after the Project names a macOS runner.
    let linux = task(None, "Linux", None).await;
    instance(linux.id).await;
    tasks_store::sql(
        "INSERT INTO task_project_runners (project_id, node, vm_template) VALUES (1, 'nick-vm', 'macos-dev')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    assert_eq!(
        platform(context(linux).await),
        "- Platform: Linux (Incus). Workspace: /srv/workspace."
    );
    // Before it has an Instance, a task follows the configuration.
    let unprovisioned = task(None, "Unprovisioned", None).await;
    assert!(platform(context(unprovisioned).await).contains("macOS (nick-vm"));

    // A macOS Instance stays macOS, on the node and template it was cloned with, after the runner goes.
    let macos = task(None, "macOS", None).await;
    instance(macos.id).await;
    tasks_store::sql("UPDATE instances SET node = 'mac-1' WHERE id = ?1")
        .unwrap()
        .bind(macos.id + 100)
        .statement()
        .await
        .unwrap();
    tasks_store::sql(
        "INSERT INTO instance_vm_templates (instance_id, template) VALUES (?1, 'sonoma')",
    )
    .unwrap()
    .bind(macos.id + 100)
    .statement()
    .await
    .unwrap();
    tasks_store::sql("DELETE FROM task_project_runners")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let prompt = context(macos).await;
    assert!(
        platform(prompt.clone()).starts_with("- Platform: macOS (mac-1 / VMPal template sonoma)."),
        "{prompt}"
    );
    assert!(!prompt.contains("DNS"), "{prompt}");
}

/// A candidate that is its own comparison point, such as a verification-only subtask delivering the previous
/// approved commit, gets a note instead of an empty `git diff X X`.
#[test]
fn identical_endpoints_give_no_empty_diff() {
    let rendered = context::render(&Facts {
        base: Some(commit(FIRST)),
        previous: Some(commit(FIRST)),
        candidate: Some(commit(FIRST)),
        ..Facts::default()
    });
    assert!(!rendered.contains("git diff"), "{rendered}");
    assert!(
        rendered.contains(&format!(
            "- Subtask diff: none, the candidate is the previous approved subtask commit {FIRST} (no new commits)."
        )),
        "{rendered}"
    );
    assert!(rendered.contains("- Task diff: none"), "{rendered}");

    let rendered = context::render(&Facts {
        base: Some(commit(BASE)),
        previous: Some(commit(FIRST)),
        candidate: Some(commit(FIRST)),
        ..Facts::default()
    });
    assert!(
        rendered.contains(&format!("- Task diff: {BASE}..{FIRST}")),
        "{rendered}"
    );
    assert!(
        !rendered.contains(&format!("{FIRST}..{FIRST}")),
        "{rendered}"
    );
}

/// The Project command's run on `CANDIDATE` for delivery handoff 7, as it settles.
fn live(kind: task_checks::Kind, checked: Checked) -> task_checks::Observation {
    task_checks::Observation::live(
        7,
        &commit(CANDIDATE),
        task_checks::Run {
            kind,
            refusal: None,
        },
        &Ok(checked),
    )
}

fn report(raw: &Value) -> orbit_proto::instance_check::CheckReport {
    serde_json::from_value(raw.clone()).unwrap()
}

fn rendered(check: task_checks::Observation) -> String {
    context::render(&Facts {
        candidate: Some(commit(CANDIDATE)),
        check: Some(check),
        ..Facts::default()
    })
}

#[test]
fn a_passing_check_states_its_report_output_and_how_to_use_them() {
    let prompt = rendered(live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 0,
            output: "cargo test\n\u{1b}[32mok\u{1b}[0m 12 passed\n".into(),
            report: Some(report(&json!({
                "status": "passed",
                "exit_code": 0,
                "failures": {"check": 0, "setup": 0},
                "steps": [{"group": "orbit", "step": "cargo test", "result": "passed"}],
            }))),
        },
    ));
    for expected in [
        &format!(
            "- Verified check observations (from the Gateway, for delivery handoff 7 of {CANDIDATE}):"
        ),
        "  - Ran: the Project's task_check command.",
        "  - Status: passed, exit code 0",
        "  - Summary: The Project check passed.",
        "  - Report: passed, exit code 0, 0 check and 0 setup failures, 1 steps.",
        "    - orbit / cargo test: passed",
        "  - Output (redacted tail, last 2 lines):\n    | cargo test\n    | ok 12 passed\n",
        "instead of re-running passing checks to transcribe their results",
        "submit a blocked verdict",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    assert!(!prompt.contains("commit locally") && !prompt.contains("run them yourself"));
    assert!(!prompt.contains("Classification"), "{prompt}");
    assert!(!prompt.contains('\u{1b}'), "{prompt}");
}

#[test]
fn a_command_without_a_report_and_a_commandless_check_say_so() {
    let missing = rendered(live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 0,
            output: String::new(),
            report: None,
        },
    ));
    assert!(
        missing.contains("  - Report: none. The command sent no structured report"),
        "{missing}"
    );
    assert!(missing.contains("  - Output: empty."), "{missing}");

    let commandless = rendered(live(
        task_checks::Kind::Verification,
        Checked {
            exit_code: 0,
            output: "HEAD verified".into(),
            report: None,
        },
    ));
    for expected in [
        "  - Ran: no command. The Project's task_check is null",
        "typed `command` deliverables were not run",
        "The candidate commit verified. The Project has no check command.",
    ] {
        assert!(commandless.contains(expected), "{expected}\n{commandless}");
    }
    assert!(!commandless.contains("Report:"), "{commandless}");
}

/// Exit code 2 alone is an ordinary check failure; only a valid setup-failure report classifies a setup failure.
#[test]
fn only_a_setup_report_classifies_a_setup_failure() {
    let exit_two = rendered(live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 2,
            output: "usage".into(),
            report: None,
        },
    ));
    assert!(
        exit_two.contains("  - Classification: check failure."),
        "{exit_two}"
    );
    assert!(!exit_two.contains("setup failure"), "{exit_two}");

    let setup = rendered(live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 2,
            output: "no docker".into(),
            report: Some(report(&json!({
                "status": "setup_failure",
                "exit_code": 2,
                "failures": {"check": 0, "setup": 1},
                "steps": [{"group": "conn", "step": "docker", "result": "failed", "failure": "setup"}],
            }))),
        },
    ));
    for expected in [
        "  - Classification: setup failure, declared by a valid structured report",
        "    - conn / docker: failed (setup)",
    ] {
        assert!(setup.contains(expected), "{expected}\n{setup}");
    }
}

/// The raw output is bounded and redacted on its own: the last lines, each cut, and credential-like runs removed.
#[test]
fn the_output_tail_is_bounded_and_redacted() {
    let secret = "ab".repeat(32);
    let mut output = String::new();
    for n in 1..=100 {
        let _ = writeln!(output, "line {n}");
    }
    let _ = writeln!(output, "token {secret}");
    output.push_str(&"x".repeat(500));
    let check = live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 0,
            output,
            report: None,
        },
    );
    let tail = check.output.as_ref().unwrap();
    assert_eq!(tail.lines.len(), task_checks::OUTPUT_LINES);
    assert_eq!(tail.omitted, 102 - task_checks::OUTPUT_LINES);
    assert!(
        tail.lines
            .iter()
            .all(|line| line.chars().count() <= task_checks::OUTPUT_LINE_CHARS)
    );
    let last = tail.lines.last().unwrap();
    assert!(last.ends_with('…'), "{last}");
    let prompt = rendered(check);
    assert!(!prompt.contains(&secret), "{prompt}");
    assert!(
        prompt.contains("  - Output (redacted tail, last 64 lines, 38 earlier lines omitted):"),
        "{prompt}"
    );
    assert!(!prompt.contains("| line 38\n"), "{prompt}");
    assert!(prompt.contains("| line 39\n"), "{prompt}");
}

/// Records a delivery handoff of `commit` in `work` and the Gateway check that settled it.
async fn kept_check(group: i64, work: i64, commit: &Commit, status: &str) -> i64 {
    let agent = store::agent_for(group, work, Role::Implementer, AgentScope::PerSubtask)
        .await
        .unwrap();
    let handoff = tasks_store::sql(
        "INSERT INTO task_handoffs (task_id, work_id, agent_id, run_id, kind, commit_sha, receipt, created_at)
         VALUES (?1, ?2, ?3, ?5, 'delivery', ?4, '{}', '2026-12-20T00:00:00Z') RETURNING id",
    )
    .unwrap()
    .bind(group)
    .bind(work)
    .bind(agent)
    .bind(commit.as_str())
    .bind(format!("run-{status}"))
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let result = Ok(Checked {
        exit_code: i64::from(status != "passed"),
        output: "raw output never kept".into(),
        report: Some(report(&json!({
            "status": if status == "passed" { "passed" } else { "check_failure" },
            "exit_code": i64::from(status != "passed"),
            "steps": [{"group": "orbit", "step": format!("{status} step"), "result": "passed"}],
        }))),
    });
    let run = task_checks::Run {
        kind: task_checks::Kind::Command,
        refusal: None,
    };
    task_checks::record(
        group,
        work,
        handoff,
        Some(Uuid::now_v7()),
        commit,
        &task_checks::Settlement::of(run, &result),
    )
    .await
    .unwrap();
    handoff
}

/// The reviewer prompt `work` queues on [`CANDIDATE`] with `pins`.
async fn review_prompt(group: &Row, work: &Row, pins: context::Pins<'_>) -> String {
    let workflow = queue_with(
        group,
        work,
        TaskOrchestration::default(),
        Role::Reviewer,
        Some(commit(CANDIDATE)),
        "Review.",
        None,
        pins,
    )
    .await
    .unwrap();
    pending_prompt(&workflow).to_owned()
}

/// A rebuilt review prompt states the kept check of its own piece of work, delivery and candidate, never another's,
/// and never output; a re-review and a correction review state the live check.
#[laravel::test(app = app)]
async fn review_prompts_state_the_candidates_own_check(_app: Application) {
    project().await;
    let group = task(None, "Work", None).await;
    let first = task(Some((group.id, 1)), "First", None).await;
    let second = task(Some((group.id, 2)), "Second", None).await;
    instance(group.id).await;
    // Another piece of work's check of the same commit, and this work's check of another commit.
    kept_check(group.id, first.id, &commit(CANDIDATE), "other-work").await;
    kept_check(group.id, second.id, &commit(REJECTED), "other-commit").await;

    let prompt = review_prompt(&group, &second, context::Pins::default()).await;
    assert!(
        prompt.contains(&format!(
            "- Verified check observations: none kept for {CANDIDATE}."
        )),
        "{prompt}"
    );
    assert!(!prompt.contains("other-work"), "{prompt}");

    let handoff = kept_check(group.id, second.id, &commit(CANDIDATE), "passed").await;
    let prompt = review_prompt(&group, &second, context::Pins::default()).await;
    for expected in [
        &format!(
            "- Verified check observations (from the Gateway, for delivery handoff {handoff} of {CANDIDATE}):"
        ),
        "  - Status: passed, exit code 0",
        "    - orbit / passed step: passed",
        "  - Output: not kept",
    ] {
        assert!(prompt.contains(expected), "{expected}\n{prompt}");
    }
    for absent in ["other-work", "other-commit", "raw output never kept"] {
        assert!(!prompt.contains(absent), "{absent}\n{prompt}");
    }

    // A re-review and a correction round's review state the check as it settled, with its output.
    review(
        group.id,
        second.id,
        json!({
            "verdict": "changes_requested",
            "commit": REJECTED,
            "blocking_findings": [{"category": "regression", "description": "Empty carts crash."}],
        }),
    )
    .await;
    let rejected = commit(REJECTED);
    let current = live(
        task_checks::Kind::Command,
        Checked {
            exit_code: 0,
            output: "fresh output".into(),
            report: None,
        },
    );
    for pins in [
        context::Pins {
            round: false,
            rejected: Some(&rejected),
            check: Some(&current),
        },
        context::Pins {
            round: true,
            rejected: None,
            check: Some(&current),
        },
    ] {
        let prompt = review_prompt(&group, &second, pins).await;
        for expected in [
            "for delivery handoff 7 of",
            "    | fresh output\n",
            "  - Report: none.",
        ] {
            assert!(prompt.contains(expected), "{expected}\n{prompt}");
        }
        assert!(!prompt.contains("passed step"), "{prompt}");
    }

    // The evidence read projection carries the failure class and the bounded report.
    let checks = task_checks::list(group.id, Some(second.id)).await.unwrap();
    let kept = checks.last().unwrap();
    assert_eq!(kept["failure"], Value::Null);
    assert_eq!(kept["report"]["steps"][0]["step"], "passed step");
    let other = &checks[0];
    assert_eq!(other["failure"], "check");
}
