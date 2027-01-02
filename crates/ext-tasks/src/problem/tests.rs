//! What each read shows as `problem`: rows and saved workflows as the workflow, the retries and the merge queue leave them.
//! The refusals and repairs that record a hold are tested where they are decided.

use chrono::TimeDelta;
use std::sync::Arc;

use laravel::Application;
use orbit_extension::task_merge::TaskReviews as _;
use serde_json::{Value, json};

use super::*;
use crate::{
    merge::Reviews,
    pulls::RECORDED,
    retries::RetryKind,
    tasks::{ListArgs, Reader},
    workflow::wake_tests::{Fake, HEAD, app, fake},
};

/// A commit published after `HEAD`.
const NEXT: &str = "9999999999999999999999999999999999999999";
const OPERATION: &str = "0190a000-0000-7000-8000-000000000001";

async fn run(statement: &'static str, id: i64, value: Option<&str>) {
    let query = store::sql(statement).unwrap().bind(id);
    // SQLite refuses a value its statement has no parameter for.
    let query = match value {
        Some(value) => query.bind(value.to_owned()),
        None => query,
    };
    query.statement().await.unwrap();
}

/// A task in `status` with `HEAD` as its published commit.
async fn task(status: &str) -> i64 {
    store::sql(
        "INSERT OR IGNORE INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    let id = store::insert(
        &store::New {
            project_id: 1,
            parent: None,
            title: "Work",
            brief: "Fix checkout",
            status,
            objectives: Some(&[crate::objective::review("test", "Verify")]),
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    publish(id, HEAD).await;
    id
}

async fn publish(id: i64, commit: &str) {
    let pull = json!({"number": id, "url": format!("https://github.com/acme/shop/pull/{id}"), "commit": commit});
    run(
        "INSERT INTO task_publications (task_id, pull_request, published_at) VALUES (?1, ?2, 't')
         ON CONFLICT (task_id) DO UPDATE SET pull_request = excluded.pull_request",
        id,
        Some(&pull.to_string()),
    )
    .await;
}

async fn workflow(id: i64, step: Value) {
    run(
        "INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)
         ON CONFLICT (task_id) DO UPDATE SET state = excluded.state",
        id,
        Some(&json!({ "step": step }).to_string()),
    )
    .await;
}

/// A turn Conn accepted and that last showed progress at `progress`.
#[derive(Clone, Copy, PartialEq)]
enum Turn {
    Runs,
    Ended,
}

fn turn(turn: Turn, progress: DateTime<Utc>) -> Value {
    json!({"Agent": {"id": 1, "candidate": null, "nudged": false, "turn": {"Accepted":
        {"run_id": "run-1", "requests": [], "terminal": turn == Turn::Ended, "last_progress_at": progress}}}})
}

fn unsent() -> Value {
    json!({"Agent": {"id": 1, "candidate": null, "nudged": false, "turn": {"Pending":
        {"request_id": OPERATION, "prompt": "Go", "event_id": null}}}})
}

/// The `problem` of `id`, the same on `task:show`, the full list and the summary list.
async fn problem(host: &Arc<Fake>, id: i64) -> Value {
    let reader = Reader {
        host: &**host,
        caller: &orbit_extension::testing::caller("operator"),
    };
    let shown = tasks::read(reader, id).await.unwrap()["problem"].clone();
    for query in [
        json!({"limit": 200}),
        json!({"limit": 200, "view": "summary"}),
    ] {
        let args = ListArgs::parse(query.as_object().unwrap()).unwrap();
        let page = tasks::list(reader, &args).await.unwrap();
        let rows = page["data"].as_array().unwrap();
        let row = rows.iter().find(|row| row["id"] == id).unwrap();
        assert_eq!(row.get("problem"), Some(&shown), "{query}");
    }
    shown
}

async fn flag(id: i64, reason: &str, since: &'static str) {
    run(
        "UPDATE tasks SET attention_reason = ?2, attention_message = 'secret_code tasks.raw' WHERE id = ?1",
        id,
        Some(reason),
    )
    .await;
    run(
        "UPDATE tasks SET attention_since = ?2 WHERE id = ?1",
        id,
        Some(since),
    )
    .await;
}

const SINCE: &str = "2026-12-01T10:00:00Z";

async fn refuse(id: i64, code: Option<&str>) {
    Reviews
        .set_admission_refusal(id, code.map(str::to_owned))
        .await
        .unwrap();
}

/// Moves everything that changed on the task `minutes` back.
async fn quiet(id: i64, minutes: i64) {
    let then = store::ts(Utc::now() - TimeDelta::minutes(minutes));
    run(
        "UPDATE tasks SET updated_at = ?2, admission_refused_at = ?2 WHERE id = ?1",
        id,
        Some(&then),
    )
    .await;
}

fn plain(text: &str) {
    assert!(
        !text.trim().is_empty() && !text.contains(['_', '`', '{']),
        "{text}"
    );
    let letters: Vec<char> = text.chars().collect();
    for around in letters.windows(3) {
        // `tasks.raw` and `task:start` join two words without a space.
        assert!(
            !(matches!(around[1], '.' | ':')
                && around[0].is_alphanumeric()
                && around[2].is_alphanumeric()),
            "{text}"
        );
    }
}

fn plain_text(text: Text) {
    plain(text.cause);
    plain(text.explanation);
    assert!(
        !text.cause.ends_with('.') && text.cause.len() <= 48,
        "{}",
        text.cause
    );
    let sentences = text.explanation.matches(". ").count() + 1;
    assert!(
        text.explanation.ends_with('.') && sentences <= 2,
        "{}",
        text.explanation
    );
}

#[test]
fn every_reason_and_refusal_has_plain_words() {
    for reason in AttentionReason::ALL {
        for conflict_round in [false, true] {
            let work = FailedPublication {
                conflict_round,
                retries: false,
            };
            let words = attention_text(*reason, &work);
            let asks = matches!(
                reason,
                AttentionReason::AgentQuestion | AttentionReason::Approval
            );
            assert_eq!(words.is_none(), asks, "{reason}");
            if let Some(words) = words {
                plain_text(words);
            }
        }
    }
    for hold in HoldReason::ALL {
        match hold_text(Some(*hold)) {
            Refused::Never => assert_eq!(*hold, HoldReason::Redrafted),
            Refused::AtOnce(text) | Refused::Stale(text) => {
                assert_ne!(text, CANNOT_MERGE, "{hold}");
                plain_text(text);
            }
        }
    }
    assert_eq!(hold_text(None), Refused::AtOnce(CANNOT_MERGE));
    for code in RECORDED.into_iter().chain(["tasks.pr_merge.brand_new"]) {
        let words = match refusal_text(code) {
            Refused::Never => continue,
            Refused::AtOnce(text) | Refused::Stale(text) => text,
        };
        // Every known refusal has its own words, an unknown one the general ones.
        assert_eq!(
            words == CANNOT_MERGE,
            code == "tasks.pr_merge.brand_new",
            "{code}"
        );
        plain_text(words);
    }
}

#[laravel::test(app = app)]
async fn attention_is_a_problem_once_no_retry_and_no_agent_is_left(_app: Application) {
    let host = fake("awake").await;
    let id = task("running").await;
    for reason in AttentionReason::ALL {
        flag(id, reason.as_str(), SINCE).await;
        let words = attention_text(*reason, &FailedPublication::default());
        let expected = words.map_or(
            Value::Null,
            |text| json!({"cause": text.cause, "explanation": text.explanation, "since": SINCE}),
        );
        assert_eq!(problem(&host, id).await, expected, "{reason}");

        for kind in retries::retried_by(*reason) {
            let budget = i64::from(kind.policy().max_attempts);
            for (attempts, error, waits) in [
                (0, Some("refused"), true),
                (budget - 1, Some("refused"), true),
                // A claimed stall resend retains only the spent budget, even without an error.
                (budget, None, *kind != RetryKind::StalledTurn),
                (budget, Some("refused"), false),
            ] {
                store::sql(
                    "INSERT OR REPLACE INTO task_retries (task_id, kind, attempts, next_at, last_error)
                     VALUES (?1, ?2, ?3, 't', ?4)",
                )
                .unwrap()
                .bind(id)
                .bind(kind.as_str())
                .bind(attempts)
                .bind(error)
                .statement()
                .await
                .unwrap();
                let shown = problem(&host, id).await;
                let wanted = if waits { &Value::Null } else { &expected };
                assert_eq!(&shown, wanted, "{reason} {kind} {attempts}");
            }
            retries::done(id, *kind).await.unwrap();
        }
        // The retry of another step says nothing about this reason.
        retries::record(id, RetryKind::Probe, "unknown", None)
            .await
            .unwrap();
        assert_eq!(problem(&host, id).await, expected, "{reason}");
        retries::done(id, RetryKind::Probe).await.unwrap();

        // An agent at work: only the node that stopped answering hides its own turn from Orbit.
        workflow(id, turn(Turn::Runs, Utc::now())).await;
        let working = if *reason == AttentionReason::NodeOffline {
            &expected
        } else {
            &Value::Null
        };
        assert_eq!(&problem(&host, id).await, working, "{reason}");
        workflow(id, turn(Turn::Ended, Utc::now())).await;
        assert_eq!(problem(&host, id).await, expected, "{reason}");
        run("DELETE FROM task_workflows WHERE task_id = ?1", id, None).await;
    }
}

#[laravel::test(app = app)]
async fn an_unknown_attention_reason_reads_as_a_general_problem(_app: Application) {
    let host = fake("awake").await;
    let id = task("running").await;
    flag(id, "solar_flare", SINCE).await;
    let shown = problem(&host, id).await;
    let general = attention_text(AttentionReason::Unknown, &FailedPublication::default()).unwrap();
    assert_eq!(shown["cause"], general.cause);
    assert!(!shown.to_string().contains("solar"), "{shown}");
}

/// A held merge and a check: the check's Operation counts only while it runs, since a restart can cut it off.
#[laravel::test(app = app)]
async fn a_running_operation_or_the_next_step_of_a_merged_round_is_no_problem(_app: Application) {
    let host = fake("awake").await;
    let id = task("running").await;
    flag(id, "pull_request_merged", SINCE).await;
    workflow(id, unsent()).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    let checking = json!({"Checking": {"handoff": 1, "commit": HEAD, "operation": OPERATION}});
    workflow(id, checking).await;
    assert_ne!(problem(&host, id).await, Value::Null);
    store::sql(
        "INSERT INTO operations (id, node, kind, params, status, created_at) VALUES (?1, (SELECT id FROM nodes WHERE name = 'n'), 'tasks.check', '{}', 'running', 't')",
    )
    .unwrap()
    .bind(OPERATION)
    .statement()
    .await
    .unwrap();
    assert_eq!(problem(&host, id).await, Value::Null);
}

#[laravel::test(app = app)]
async fn a_failed_round_publication_says_how_to_retry_it(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    flag(id, "publish_failed", SINCE).await;
    let state = json!({"merge_round": {"head": HEAD, "base": NEXT, "base_branch": "main"},
        "step": {"Approved": HEAD}});
    run(
        "INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)",
        id,
        Some(&state.to_string()),
    )
    .await;
    assert_eq!(
        problem(&host, id).await["cause"],
        "Resolved conflict not published"
    );
}

#[laravel::test(app = app)]
async fn the_end_of_a_task_clears_every_problem_but_what_ending_it_raised(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    settle(id, Decision::Conflict, Some(HoldReason::ConflictMoved))
        .await
        .unwrap();
    refuse(id, Some("tasks.pr_merge.outside_author")).await;
    assert_eq!(problem(&host, id).await["cause"], "Merge conflict");
    store::end(id, TaskStatus::Cancelled, Utc::now())
        .await
        .unwrap();
    assert_eq!(problem(&host, id).await, Value::Null);
    for reason in AttentionReason::ALL {
        flag(id, reason.as_str(), SINCE).await;
        let stays = matches!(
            reason,
            AttentionReason::UnsavedWork | AttentionReason::CleanupFailed
        );
        assert_eq!(!problem(&host, id).await.is_null(), stays, "{reason}");
    }
}

#[laravel::test(app = app)]
async fn normal_waits_to_start_are_no_problem(_app: Application) {
    let host = fake("awake").await;
    for status in ["backlog", "todo"] {
        let id = task(status).await;
        store::enqueue(id, &format!("copy-{id}"), Utc::now())
            .await
            .unwrap();
        for code in [
            orbit_extension::INSTANCE_TASK_CAPACITY_REACHED,
            crate::dependencies::BLOCKED,
        ] {
            run(
                "UPDATE task_start_queue SET waiting_code = ?2, waiting_message = 'Waits', waiting_since = start_requested_at
                 WHERE task_id = ?1",
                id,
                Some(code),
            )
            .await;
            quiet(id, 600).await;
            assert_eq!(problem(&host, id).await, Value::Null, "{status} {code}");
        }
    }
}

#[laravel::test(app = app)]
async fn a_merge_refusal_is_a_problem_at_once_after_an_hour_or_never(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    workflow(id, json!({"Approved": HEAD})).await;
    let mut seen = [0; 3];
    for code in RECORDED.into_iter().chain(["tasks.pr_merge.brand_new"]) {
        refuse(id, Some(code)).await;
        let mut set = Vec::new();
        for minutes in [0, 59, 60, 6000] {
            quiet(id, minutes).await;
            let shown = problem(&host, id).await;
            assert!(!shown.to_string().contains("pr_merge"), "{shown}");
            set.push(!shown.is_null());
        }
        let (group, expected) = match code.rsplit('.').next().unwrap() {
            "auto_merge_off" | "manually_dequeued" | "not_ready" | "dependency_waiting" => {
                (0, [false; 4])
            }
            "outside_author"
            | "outside_task"
            | "direct_merge_refused"
            | "enqueue_refused"
            | "orbit_project"
            | "orbit_base"
            | "orbit_default"
            | "orbit_queue"
            | "orbit_policy"
            | "orbit_policy_unread"
            | "ci_repeated_failure" => (1, [true; 4]),
            _ => (2, [false, false, true, true]),
        };
        seen[group] += 1;
        assert_eq!(set, expected, "{code}");
    }
    assert_eq!(seen, [4, 11, 10]);
}

/// An old refusal says nothing while the task is worked on, after a new head, or once the pull request merged.
#[laravel::test(app = app)]
async fn an_old_refusal_waits_for_the_agent_and_goes_with_its_head(_app: Application) {
    let host = fake("awake").await;
    let id = task("reviewing").await;
    refuse(id, Some("tasks.pr_merge.ci_not_green")).await;
    quiet(id, 600).await;
    for step in [turn(Turn::Runs, Utc::now()), unsent()] {
        workflow(id, step).await;
        assert_eq!(problem(&host, id).await, Value::Null);
    }
    // The agent just stopped: the hour starts now.
    workflow(id, turn(Turn::Ended, Utc::now() - TimeDelta::minutes(59))).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    workflow(id, turn(Turn::Ended, Utc::now() - TimeDelta::minutes(60))).await;
    assert_eq!(problem(&host, id).await["cause"], "Checks have not passed");
    // A repair round of the task.
    run(
        "UPDATE tasks SET status = 'running' WHERE id = ?1",
        id,
        None,
    )
    .await;
    assert_eq!(problem(&host, id).await, Value::Null);
    run(
        "UPDATE tasks SET status = 'reviewing' WHERE id = ?1",
        id,
        None,
    )
    .await;

    let refused_at = async || find(id).await.merge.refused_at.unwrap();
    let before = (refused_at().await, find(id).await.updated_at);
    refuse(id, Some("tasks.pr_merge.ci_not_green")).await;
    assert_eq!((refused_at().await, find(id).await.updated_at), before);
    publish(id, NEXT).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    // Recorded again for the new head, it is a new refusal here, but no change of the task for task insights.
    refuse(id, Some("tasks.pr_merge.ci_not_green")).await;
    assert!(refused_at().await > before.0);
    assert_eq!(find(id).await.updated_at, before.1);
    assert_eq!(problem(&host, id).await, Value::Null);
    quiet(id, 60).await;
    assert_ne!(problem(&host, id).await, Value::Null);
    run(
        "UPDATE tasks SET merged_at = '2026-12-01T10:00:00Z' WHERE id = ?1",
        id,
        None,
    )
    .await;
    assert_eq!(problem(&host, id).await, Value::Null);
}

async fn find(id: i64) -> Row {
    tasks::find(id).await.unwrap()
}

/// A refusal from before refusals named their commit counts from its own time once a reconciliation records it again.
#[laravel::test(app = app)]
async fn a_refusal_already_stuck_shows_at_the_next_reconciliation(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    refuse(id, Some("tasks.pr_merge.conflict")).await;
    quiet(id, 600).await;
    run(
        "UPDATE tasks SET admission_refused_head = NULL WHERE id = ?1",
        id,
        None,
    )
    .await;
    assert_eq!(problem(&host, id).await, Value::Null);
    refuse(id, Some("tasks.pr_merge.conflict")).await;
    let shown = problem(&host, id).await;
    assert_eq!(shown["cause"], "Merge conflict");
    assert_eq!(shown["since"], json!(find(id).await.merge.refused_at));
}

/// Records a repair of `check` on `branch`, by task `repair`, that ended `ended` ago or still runs.
async fn repair(repair: i64, branch: &str, check: &str, ended: Option<&str>) {
    store::sql(
        "INSERT OR REPLACE INTO task_main_repairs
             (id, project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at)
         VALUES (?1, 1, ?2, 'e', ?3, ?1, 't', CASE WHEN ?4 IS NULL THEN NULL ELSE datetime('now', ?4) END)",
    )
    .unwrap()
    .bind(repair)
    .bind(branch.to_owned())
    .bind(check.to_owned())
    .bind(ended.map(str::to_owned))
    .statement()
    .await
    .unwrap();
}

/// A repair of the check the task waits for counts as work; one of another check or branch says nothing about it.
#[laravel::test(app = app)]
async fn a_red_base_branch_is_silent_only_for_the_repair_it_waits_for(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    refuse(id, Some(MAIN_RED)).await;
    store::await_base(id, "main", &["lint", "test"])
        .await
        .unwrap();
    quiet(id, 600).await;
    let stuck = problem(&host, id).await;
    assert_eq!(stuck["cause"], "Target branch is broken");
    for ended in [None, Some("-1 minutes")] {
        repair(90, "main", "build", ended).await;
        repair(91, "release", "lint", ended).await;
        assert_eq!(problem(&host, id).await, stuck, "{ended:?}");
    }
    for (ended, silent) in [
        (None, true),
        (Some("-59 minutes"), true),
        (Some("-61 minutes"), false),
    ] {
        repair(92, "main", "lint", ended).await;
        assert_eq!(problem(&host, id).await.is_null(), silent, "{ended:?}");
    }
}

/// Another live head ends what was recorded for the last one, also when the task published neither, but not the refusal
/// admission decides on nor the clock of task insights.
#[laravel::test(app = app)]
async fn a_new_live_head_starts_over(_app: Application) {
    const REVIEW: &str = "tasks.pr_merge.review_required";

    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    let see = async |head: &str| {
        observe_head(id, &Commit::parse(head).unwrap())
            .await
            .unwrap();
    };
    see(HEAD).await;
    refuse(id, Some(REVIEW)).await;
    quiet(id, 60).await;
    see(HEAD).await;
    assert_eq!(problem(&host, id).await["cause"], "Approval missing");
    settle(id, Decision::Conflict, Some(HoldReason::ConflictMoved))
        .await
        .unwrap();
    let updated = find(id).await.updated_at;

    see(NEXT).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    // The same refusal of the new head has its own hour.
    refuse(id, Some(REVIEW)).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    let row = find(id).await;
    assert_eq!(row.admission_refusal.as_deref(), Some(REVIEW));
    assert_eq!(row.updated_at, updated);
    quiet(id, 60).await;
    assert_ne!(problem(&host, id).await, Value::Null);
}

/// Rules GitHub did not answer show at once beside the refusal the task waits with, never in place of a hold that says
/// more, and go with their own decision.
#[laravel::test(app = app)]
async fn an_unread_policy_shows_beside_the_refusal_and_after_every_other_hold(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    let policy = async |hold| settle(id, Decision::Policy, hold).await.unwrap();
    for code in [MAIN_RED, "tasks.pr_merge.ci_retry"] {
        refuse(id, Some(code)).await;
        policy(Some(HoldReason::PolicyUnread)).await;
        let shown = problem(&host, id).await;
        assert_eq!(shown["cause"], "Rules of main could not be read", "{code}");
        assert_eq!(find(id).await.admission_refusal.as_deref(), Some(code));
        policy(None).await;
        assert_eq!(problem(&host, id).await, Value::Null, "{code}");
    }
    settle(id, Decision::Conflict, Some(HoldReason::ConflictMoved))
        .await
        .unwrap();
    policy(Some(HoldReason::PolicyUnread)).await;
    assert_eq!(problem(&host, id).await["cause"], "Merge conflict");
    policy(None).await;
    assert_eq!(problem(&host, id).await["cause"], "Merge conflict");
}

/// A person's re-draft outranks every hold and refusal; a draft someone else pushed to waits its hour.
#[laravel::test(app = app)]
async fn a_draft_is_judged_by_who_changed_it(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    refuse(id, Some("tasks.pr_merge.outside_task")).await;
    settle(id, Decision::Conflict, Some(HoldReason::ConflictInstance))
        .await
        .unwrap();
    assert_ne!(problem(&host, id).await, Value::Null);
    settle(id, Decision::Redraft, Some(HoldReason::Redrafted))
        .await
        .unwrap();
    assert_eq!(problem(&host, id).await, Value::Null);
    settle(id, Decision::Redraft, None).await.unwrap();

    refuse(id, None).await;
    settle(id, Decision::Ownership, Some(HoldReason::DraftMoved))
        .await
        .unwrap();
    for (minutes, stuck) in [(59, false), (60, true)] {
        quiet(id, minutes).await;
        let then = store::ts(Utc::now() - TimeDelta::minutes(minutes));
        run(
            "UPDATE tasks SET merge_hold_at = ?2 WHERE id = ?1",
            id,
            Some(&then),
        )
        .await;
        assert_eq!(!problem(&host, id).await.is_null(), stuck, "{minutes}");
    }
}

/// A recorded hold is a problem at once, keeps its time while it stands and goes with a new head, a new turn or its own
/// decision. A conflict's hold comes before the base branch's.
#[laravel::test(app = app)]
async fn a_recorded_hold_is_a_problem_until_the_task_moves_on(_app: Application) {
    let host = fake("awake").await;
    let id = task("waiting_for_review").await;
    let updated = find(id).await.updated_at;
    let hold = async |hold| settle(id, Decision::Conflict, hold).await.unwrap();
    let base = async |hold| settle(id, Decision::BaseRepair, hold).await.unwrap();

    hold(Some(HoldReason::ConflictConversation)).await;
    let first = problem(&host, id).await;
    assert_eq!(first["cause"], "Merge conflict");
    hold(Some(HoldReason::ConflictConversation)).await;
    base(Some(HoldReason::BaseRepairSpent)).await;
    base(None).await;
    assert_eq!(problem(&host, id).await, first);
    // The board's other clock does not move.
    assert_eq!(find(id).await.updated_at, updated);

    // An agent at work, a pending dispatch retry, then a new head.
    workflow(id, turn(Turn::Runs, Utc::now())).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    workflow(id, json!({"Approved": HEAD})).await;
    assert_eq!(problem(&host, id).await, first);
    retries::record(
        id,
        RetryKind::TurnDispatch,
        "conn.provider_cli_missing: x",
        None,
    )
    .await
    .unwrap();
    assert_eq!(problem(&host, id).await, Value::Null);
    retries::done(id, RetryKind::TurnDispatch).await.unwrap();
    assert_eq!(problem(&host, id).await, first);
    publish(id, NEXT).await;
    assert_eq!(problem(&host, id).await, Value::Null);
    hold(Some(HoldReason::ConflictConversation)).await;
    assert_ne!(problem(&host, id).await, Value::Null);
    hold(None).await;
    assert_eq!(problem(&host, id).await, Value::Null);

    // The base branch's hold counts while the task still waits for that branch.
    refuse(id, Some(MAIN_RED)).await;
    base(Some(HoldReason::BaseRepairSpent)).await;
    assert_eq!(problem(&host, id).await["cause"], "Target branch is broken");
    hold(None).await;
    assert_ne!(problem(&host, id).await, Value::Null);
    refuse(id, None).await;
    assert_eq!(problem(&host, id).await, Value::Null);

    // A new round takes the task on: both the hold and any recorded admission refusal clear immediately.
    hold(Some(HoldReason::ConflictRepeated)).await;
    refuse(id, Some("tasks.pr_merge.conflict")).await;
    assert_ne!(problem(&host, id).await, Value::Null);
    workflow(id, json!({"Approved": HEAD})).await;
    tasks::transaction(workflow::begin_fixup(id, "correction:1", "Change it"))
        .await
        .unwrap();
    let recovered = find(id).await;
    assert!(recovered.merge.hold.is_none());
    assert!(recovered.admission_refusal.is_none());
    assert!(recovered.merge.refused_head.is_none());
    assert!(recovered.merge.refused_at.is_none());
    assert_eq!(problem(&host, id).await, Value::Null);

    // Project-level `auto_merge_off` is not a transient PR error and stays preserved across recovery turns.
    refuse(id, Some("tasks.pr_merge.auto_merge_off")).await;
    workflow(id, json!({"Approved": HEAD})).await;
    tasks::transaction(workflow::begin_fixup(id, "correction:2", "Change again"))
        .await
        .unwrap();
    assert_eq!(
        find(id).await.admission_refusal.as_deref(),
        Some("tasks.pr_merge.auto_merge_off")
    );

    // A hold another version recorded.
    hold(Some(HoldReason::ConflictRepeated)).await;
    run(
        "UPDATE tasks SET merge_hold = 'solar_flare' WHERE id = ?1",
        id,
        None,
    )
    .await;
    assert_eq!(problem(&host, id).await["cause"], CANNOT_MERGE.cause);
}
