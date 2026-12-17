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
            pr_mode: None,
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
            node: "nick-vm".into(),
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
    assert!(prompt.contains("task_check `cargo test`"), "{prompt}");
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
        prompt.contains(&format!("Task diff: git diff {BASE} {CANDIDATE}")),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("Subtask diff: git diff {FIRST} {CANDIDATE}")),
        "{prompt}"
    );
    assert!(!prompt.contains("Repair diff"), "{prompt}");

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
        },
    )
    .await
    .unwrap();
    let prompt = pending_prompt(&rereview);
    assert!(
        prompt.contains(&format!("Repair diff: git diff {REJECTED} {CANDIDATE}")),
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
        rendered.contains(&format!("- Task diff: git diff {BASE} {FIRST}")),
        "{rendered}"
    );
    assert!(
        !rendered.contains(&format!("git diff {FIRST} {FIRST}")),
        "{rendered}"
    );
}
