use laravel::Application;
use orbit_extension::AcceptedTaskTurn;
use orbit_proto::{
    conn::ReceiptFile,
    rpc::{TaskTurnModel, TaskTurnTarget},
};

use super::*;

const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "0123456789abcdef0123456789abcdef01234568";

pub(super) fn delivery() -> Value {
    json!({
        "candidate_commit": HEAD,
        "check_results": [{"command": "cargo test", "status": "passed"}],
        "verification_summary": "The targeted tests passed.",
    })
}

fn approved(commit: &str) -> Value {
    json!({
        "verdict": "approved",
        "commit": commit,
        "blocking_findings": [],
        "title": "Fix checkout",
        "body": "Describe what changed.",
    })
}

fn changes_requested() -> Value {
    json!({
        "verdict": "changes_requested",
        "commit": HEAD,
        "blocking_findings": [{"category": "regression", "description": "Empty carts crash."}],
    })
}

pub(super) fn finished(run: &str) -> Event {
    Event::TurnFinished { run_id: run.into() }
}

/// The node's settle for Conn's result run `latest`, with the receipt files the Hub reads for it by handoff ID.
pub(super) fn settled(
    latest: &str,
    receipts: &[(&str, ReceiptFile)],
) -> (Event, Vec<(String, ReceiptFile)>) {
    (
        Event::WorkSettled {
            run_id: latest.into(),
        },
        receipts
            .iter()
            .map(|(id, receipt)| ((*id).to_owned(), receipt.clone()))
            .collect(),
    )
}

/// `run` ends and the thread's work settles right after, with `file` as `run`'s receipt: the
/// transition the settle causes. Each call is a new settle, with its own result run.
fn end(agent: &mut ActiveAgent, run: &str, file: ReceiptFile) -> Transition {
    static SETTLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let result = format!(
        "{run}:wake-{}",
        SETTLES.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    agent.observe(
        &finished(run),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    let (settle, files) = settled(&result, &[(run, file)]);
    agent.observe(&settle, ObserveMode::Automated, &files, Contract::default())
}

/// Orbit's next prompt to `agent` (a nudge or a retry) was accepted as `run`, with `run` as its handoff ID too.
pub(super) fn dispatch(agent: &mut ActiveAgent, run: &str) {
    dispatch_with_handoff(agent, run, run);
}

/// An accepted dispatch with handoff ID `handoff` and Conn run `run`, as `dispatch_inner` records it.
fn dispatch_with_handoff(agent: &mut ActiveAgent, handoff: &str, run: &str) {
    agent.turn = Turn::Accepted {
        run_id: run.into(),
        requests: Vec::new(),
        terminal: false,
        ended: false,
        later: Vec::new(),
        accepted_at: None,
        last_progress_at: None,
        baseline_progress: None,
        progress: None,
        checkpoint: None,
        ended_at: None,
        unreachable: false,
    };
    remember(&mut agent.handoffs, handoff);
}

pub(super) fn present(value: &Value) -> ReceiptFile {
    ReceiptFile::Present(value.to_string())
}

pub(super) fn active(candidate: Option<Commit>) -> ActiveAgent {
    ActiveAgent {
        id: 1,
        candidate,
        nudged: false,
        correcting: false,
        settled: Vec::new(),
        handoffs: vec!["run-1".into()],
        review_dispatch: None,
        turn: Turn::Accepted {
            run_id: "run-1".into(),
            requests: Vec::new(),
            terminal: false,
            ended: false,
            later: Vec::new(),
            accepted_at: None,
            last_progress_at: None,
            baseline_progress: None,
            progress: None,
            checkpoint: None,
            ended_at: None,
            unreachable: false,
        },
    }
}

#[test]
fn task_receipt_parser_checks_types_and_binds_the_review_to_the_candidate() {
    assert!(matches!(
        end(&mut active(None), "run-1", present(&delivery())),
        Transition::Deliver(..)
    ));
    for field in ["candidate_commit", "verification_summary"] {
        let mut incomplete = delivery();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(
            receipt::read::<Delivery>(&present(&incomplete)).is_err(),
            "{field}"
        );
    }
    let mut bad = delivery();
    bad["candidate_commit"] = json!("01234567");
    assert!(receipt::read::<Delivery>(&present(&bad)).is_err());
    bad = delivery();
    bad["check_results"][0]["status"] = json!(true);
    assert!(receipt::read::<Delivery>(&present(&bad)).is_err());

    let mut reviewer = active(Commit::parse(HEAD));
    assert!(matches!(
        end(&mut reviewer, "run-1", present(&approved(OTHER))),
        Transition::Nudge(_)
    ));
    assert!(matches!(
        end(&mut reviewer, "run-1", present(&approved(HEAD))),
        Transition::Review(..)
    ));
    for field in ["title", "body", "blocking_findings"] {
        let mut incomplete = approved(HEAD);
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(
            receipt::read::<Review>(&present(&incomplete)).is_err(),
            "{field}"
        );
    }
    let mut wrong = changes_requested();
    wrong["blocking_findings"][0]["category"] = json!("cosmetic");
    assert!(receipt::read::<Review>(&present(&wrong)).is_err());
    wrong["blocking_findings"] = json!([]);
    let empty = receipt::read::<Review>(&present(&wrong)).unwrap();
    assert!(empty.settle(&Inventory::default()).is_err());
    wrong = changes_requested();
    wrong["verdict"] = json!("approved");
    wrong["title"] = json!("Title");
    wrong["body"] = json!("Body");
    assert!(receipt::read::<Review>(&present(&wrong)).is_err());
}

#[test]
fn task_attention_matches_requests_and_nudges_once_per_receipt() {
    let mut implementer = active(None);
    let input = |run: &str| Event::Input {
        request_id: "question".into(),
        run_id: Some(run.into()),
    };
    let clear = |request: &str| Event::Cleared {
        request_id: request.into(),
    };
    assert!(matches!(
        implementer.observe(
            &input("old-run"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(
            &input("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::AgentQuestion)
    ));
    assert!(matches!(
        implementer.observe(
            &input("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(
            &Event::Approval {
                request_id: "approval".into(),
                run_id: Some("run-1".into())
            },
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::Approval)
    ));
    assert!(matches!(
        implementer.observe(
            &clear("other"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    assert!(matches!(
        implementer.observe(
            &clear("approval"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::AgentQuestion)
    ));
    assert!(matches!(
        implementer.observe(
            &clear("question"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Resume
    ));

    assert!(matches!(
        end(&mut implementer, "run-1", ReceiptFile::Missing),
        Transition::Nudge(_)
    ));
    implementer.queue_prompt("write the receipt".into());
    assert!(matches!(
        end(&mut implementer, "run-1", ReceiptFile::Missing),
        Transition::Ignore
    ));
    dispatch(&mut implementer, "run-2");
    assert!(matches!(
        end(&mut implementer, "run-1", ReceiptFile::Missing),
        Transition::Ignore
    ));
    assert!(matches!(
        end(
            &mut implementer,
            "run-2",
            ReceiptFile::Present("{broken".into())
        ),
        Transition::MissingReceipt(_)
    ));
    assert!(matches!(
        end(&mut implementer, "run-2", ReceiptFile::Missing),
        Transition::Ignore
    ));
    assert!(matches!(
        end(&mut implementer, "run-2", present(&delivery())),
        Transition::Deliver(..)
    ));

    let mut failed = active(None);
    let failure = Event::TurnFailed {
        run_id: "run-1".into(),
        error_class: Some("provider".into()),
        error_code: None,
        error_reason: None,
    };
    // The settled work and its receipts decide an automated turn. An interactive edit shows its failure at once.
    assert!(matches!(
        failed.observe(&failure, ObserveMode::Automated, &[], Contract::default()),
        Transition::Unconfirmed(_)
    ));
    assert!(matches!(
        failed.observe(&failure, ObserveMode::InteractiveEditing, &[], Contract::default()),
        Transition::Failed(message, _) if message == "The agent turn failed in Conn (provider)."
    ));
    assert!(matches!(
        failed.observe(
            &failure,
            ObserveMode::InteractiveEditing,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
}

/// A run ends while the agent's background command or subagent still works; the agent writes
/// the receipt in a later run. Nothing happens at the accepted run's end; the settle after it
/// hands off once, from the accepted run's receipt.
#[test]
fn a_receipt_written_after_the_run_ended_waits_for_work_settled() {
    let mut implementer = active(None);
    assert!(matches!(
        implementer.observe(
            &finished("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ended
    ));
    assert!(matches!(
        implementer.observe(
            &finished("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    // The wake's run ends (recorded as part of this turn); the receipt is in place now.
    assert!(matches!(
        implementer.observe(
            &finished("wake-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ended
    ));
    assert!(!implementer.nudged);
    let done = settled(
        "wake-1",
        &[
            ("run-1", present(&delivery())),
            ("wake-1", ReceiptFile::Missing),
        ],
    );
    assert!(matches!(
        implementer.observe(
            &done.0,
            ObserveMode::Automated,
            &done.1,
            Contract::default()
        ),
        Transition::Deliver(..)
    ));
    assert!(!implementer.nudged);

    // The same holds for an interactive turn: it ends when the work settles.
    let mut interactive = active(None);
    assert!(matches!(
        interactive.observe(
            &finished("run-1"),
            ObserveMode::InteractiveEditing,
            &[],
            Contract::default()
        ),
        Transition::Ended
    ));
    assert!(matches!(
        interactive.observe(
            &done.0,
            ObserveMode::InteractiveEditing,
            &done.1,
            Contract::default()
        ),
        Transition::InteractiveEnded(Some(_))
    ));
}

/// A settle Orbit sees before the accepted run's `turn_finished` (the previous turn's, or one
/// replayed out of order) changes nothing.
#[test]
fn work_settled_before_the_accepted_run_ended_changes_nothing() {
    let mut implementer = active(None);
    for early in [
        settled("run-0", &[("run-0", ReceiptFile::Missing)]),
        settled("run-1", &[("run-1", present(&delivery()))]),
    ] {
        assert!(matches!(
            implementer.observe(
                &early.0,
                ObserveMode::Automated,
                &early.1,
                Contract::default()
            ),
            Transition::Ignore
        ));
    }
    assert!(matches!(
        implementer.turn,
        Turn::Accepted {
            terminal: false,
            ended: false,
            ..
        }
    ));
    assert!(!implementer.nudged);
    assert!(matches!(
        end(&mut implementer, "run-1", present(&delivery())),
        Transition::Deliver(..)
    ));
}

/// Settled without a valid receipt: one nudge. The nudge's run settles without one too:
/// `MissingReceipt`. A receipt the node could not use (oversized, or a run ID that is not a
/// file name) counts as none, and so does a receipt for another run.
#[test]
fn settled_without_a_receipt_nudges_once_then_flags_missing_receipt() {
    let mut implementer = active(None);
    implementer.observe(
        &finished("run-1"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    let others = settled("run-1", &[("wake-1", present(&delivery()))]);
    assert!(matches!(
        implementer.observe(
            &others.0,
            ObserveMode::Automated,
            &others.1,
            Contract::default()
        ),
        Transition::Nudge(_)
    ));
    implementer.queue_prompt("write the receipt".into());
    dispatch(&mut implementer, "run-2");
    assert!(matches!(
        end(&mut implementer, "run-2", ReceiptFile::Invalid),
        Transition::MissingReceipt(_)
    ));
    // A retry's work prompt hands off the same work: the spent nudge stays spent.
    implementer.handoffs.clear();
    implementer.queue_prompt("retry the turn".into());
    assert!(!implementer.correcting);
    dispatch(&mut implementer, "run-3");
    assert!(matches!(
        end(&mut implementer, "run-3", ReceiptFile::Missing),
        Transition::MissingReceipt(_)
    ));
    let mut unreadable = active(None);
    assert!(matches!(
        end(&mut unreadable, "run-1", ReceiptFile::Unreadable),
        Transition::Nudge(_)
    ));
    // A turn that starts with the correction spent, as the repair of a failed objective does, gets none.
    let mut repairing = active(None);
    repairing.nudged = true;
    assert!(matches!(
        end(&mut repairing, "run-1", ReceiptFile::Missing),
        Transition::MissingReceipt(_)
    ));
}

/// A settle repeated for a result run already decided on (a replay, a reconnect, a relay
/// restart) decides nothing, even after the nudge's run ended: one missed receipt is one
/// nudge, never a nudge and `MissingReceipt`.
#[test]
fn a_repeated_settle_for_the_same_result_run_decides_once() {
    let mut implementer = active(None);
    let first = settled("wake-1", &[("run-1", ReceiptFile::Missing)]);
    implementer.observe(
        &finished("run-1"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    assert!(matches!(
        implementer.observe(
            &first.0,
            ObserveMode::Automated,
            &first.1,
            Contract::default()
        ),
        Transition::Nudge(_)
    ));
    implementer.queue_prompt("write the receipt".into());
    assert!(matches!(
        implementer.observe(
            &first.0,
            ObserveMode::Automated,
            &first.1,
            Contract::default()
        ),
        Transition::Ignore
    ));
    dispatch(&mut implementer, "run-2");
    implementer.observe(
        &finished("run-2"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    assert!(matches!(
        implementer.observe(
            &first.0,
            ObserveMode::Automated,
            &first.1,
            Contract::default()
        ),
        Transition::Ignore
    ));
    let (settle, files) = settled("run-2", &[("run-2", present(&delivery()))]);
    assert!(matches!(
        implementer.observe(&settle, ObserveMode::Automated, &files, Contract::default()),
        Transition::Deliver(..)
    ));
}

/// Conn refused to report when the work settles: the turn end it belongs to shows it, once.
/// A refusal left over from an earlier end changes nothing on a later turn, also while that
/// turn still runs; one after a wake of the accepted run counts.
#[test]
fn a_refused_wait_applies_only_to_its_own_turn_end() {
    let refusal = |run: &str| Event::WaitRefused {
        run_id: run.into(),
        message: "Conn Server refused to report when the agent's work settles: unknown tool".into(),
    };
    let mut implementer = active(None);
    assert!(matches!(
        implementer.observe(
            &refusal("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    implementer.observe(
        &finished("run-1"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    assert!(matches!(
        implementer.observe(&refusal("run-1"), ObserveMode::Automated, &[], Contract::default()),
        Transition::Unusable(message, TurnFailureReason::Unconfirmed) if message.ends_with("unknown tool")
    ));
    assert!(matches!(
        implementer.observe(
            &refusal("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));

    // The nudge's turn: run-1's leftover refusal arrives while run-2 runs, and after it ended.
    let mut nudged = active(None);
    nudged.observe(
        &finished("run-1"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    nudged.queue_prompt("write the receipt".into());
    dispatch(&mut nudged, "run-2");
    assert!(matches!(
        nudged.observe(
            &refusal("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    nudged.observe(
        &finished("run-2"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    assert!(matches!(
        nudged.observe(
            &refusal("run-1"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    // A wake of run-2 ends; the wait after it is refused: that is this turn's.
    assert!(matches!(
        nudged.observe(
            &finished("wake-2"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ended
    ));
    assert!(matches!(
        nudged.observe(
            &refusal("wake-2"),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Unusable(_, TurnFailureReason::Unconfirmed)
    ));
}

/// After a nudge, a valid receipt named after any run Orbit dispatched to the agent in this
/// step hands off, the role prompt's or the nudge's, and the handoff names that run. One
/// named after an earlier step's run or a run Orbit did not dispatch is refused.
#[test]
fn a_receipt_of_any_run_dispatched_in_the_step_hands_off() {
    let nudged = || {
        let mut agent = active(None);
        assert!(matches!(
            end(&mut agent, "run-1", ReceiptFile::Missing),
            Transition::Nudge(_)
        ));
        agent.queue_prompt("write the receipt".into());
        dispatch(&mut agent, "run-2");
        agent.observe(
            &finished("run-2"),
            ObserveMode::Automated,
            &[],
            Contract::default(),
        );
        agent
    };
    for named in ["run-1", "run-2"] {
        let mut agent = nudged();
        let done = settled("wake-9", &[(named, present(&delivery()))]);
        assert!(
            matches!(
                agent.observe(&done.0, ObserveMode::Automated, &done.1, Contract::default()),
                Transition::Deliver(run, _) if run == named
            ),
            "{named}"
        );
    }
    // The accepted run's receipt wins over an older one.
    let mut agent = nudged();
    let both = settled(
        "wake-9",
        &[
            ("run-1", present(&delivery())),
            ("run-2", present(&delivery())),
        ],
    );
    assert!(matches!(
        agent.observe(&both.0, ObserveMode::Automated, &both.1, Contract::default()),
        Transition::Deliver(run, _) if run == "run-2"
    ));
    // An earlier step's run (another ActiveAgent's) and an undispatched run: refused.
    for foreign in ["run-0-previous-step", "run:thread:7"] {
        let mut agent = nudged();
        let done = settled("wake-9", &[(foreign, present(&delivery()))]);
        assert!(
            matches!(
                agent.observe(
                    &done.0,
                    ObserveMode::Automated,
                    &done.1,
                    Contract::default()
                ),
                Transition::MissingReceipt(_)
            ),
            "{foreign}"
        );
    }
    // A review still has to name the candidate, whichever dispatched run it is named after.
    let mut reviewer = active(Commit::parse(HEAD));
    reviewer.observe(
        &finished("run-1"),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    let wrong = settled("wake-1", &[("run-1", present(&approved(OTHER)))]);
    assert!(matches!(
        reviewer.observe(
            &wrong.0,
            ObserveMode::Automated,
            &wrong.1,
            Contract::default()
        ),
        Transition::Nudge(_)
    ));
}

// ---- one correction per handoff ----

/// Conn Server's read of the task checkout on its branch at `head`, with `pending` not committed.
fn left(head: &str, pending: &[&str]) -> orbit_proto::conn::Work {
    let mut row = wake_tests::checkout_row(orbit_proto::INSTANCE_WORKSPACE, pending, 1, 0);
    row["work"]["headCommit"] = json!(head);
    wake_tests::conn_server_work("dirty", &[row])
}

fn leaves(fake: &wake_tests::Fake, work: orbit_proto::conn::Work) {
    *fake.work_reply.lock().unwrap() = Some(Ok(work));
}

fn delivers(commit: &str) -> ReceiptFile {
    present(&super::review_guard_tests::delivery_of(
        &Commit::parse(commit).unwrap(),
    ))
}

/// A started implementer: the task, its fake Host, its thread and its first handoff ID.
async fn started() -> (i64, std::sync::Arc<wake_tests::Fake>, String, String) {
    let group = wake_tests::task_with_instance().await;
    let workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    store::save(group.id, &workflow).await.unwrap();
    let fake = wake_tests::fake("awake").await;
    Box::pin(start_claimed(&fake.host(), group.id))
        .await
        .unwrap();
    let first = wake_tests::handoff_in(&prompts(&fake)[0]);
    let thread = wake_tests::thread_of(group.id).await;
    (group.id, fake, thread, first)
}

fn prompts(fake: &wake_tests::Fake) -> Vec<String> {
    fake.prompts.lock().unwrap().clone()
}

async fn implementer(task: i64) -> ActiveAgent {
    match store::workflow(task).await.unwrap().unwrap().step {
        Step::Agent(active) if active.candidate.is_none() => active,
        step => panic!("expected the implementer, got {step:?}"),
    }
}

async fn flag_of(task: i64) -> Option<(AttentionReason, String)> {
    let attention = tasks::find(task).await.unwrap().attention?;
    Some((attention.reason, attention.message.unwrap_or_default()))
}

async fn asleep(fake: &wake_tests::Fake) {
    for _ in 0..400 {
        if *fake.power.lock().unwrap() == "asleep" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the task did not park: {:?}", fake.calls());
}

/// The first turn leaves `pending` and a receipt of the commit `received`, if any. The same worker gets one correction that
/// names each defect, whatever is repeated, and a complete second handoff goes on once.
async fn corrected_once(pending: &[&str], received: Option<&str>) {
    let (task, fake, thread, first) = started().await;
    let host = fake.host();
    leaves(&fake, left(HEAD, pending));
    let files: Vec<_> = received
        .map(|commit| (first.as_str(), delivers(commit)))
        .into_iter()
        .collect();
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &files)).await;

    let sent = prompts(&fake);
    assert_eq!(sent.len(), 2, "one correction");
    let correction = &sent[1];
    let second = wake_tests::handoff_in(correction);
    assert_ne!(first, second);
    for path in pending {
        assert!(
            correction.contains(&format!("\n- {path:?}\n")),
            "{path:?} in {correction}"
        );
    }
    assert_eq!(
        correction.contains(&format!(
            "without a valid delivery receipt: no receipt was written under handoff ID {first}"
        )),
        received.is_none(),
        "{correction}"
    );
    if pending.is_empty() {
        assert!(correction.contains("Do no other work"), "{correction}");
    } else {
        assert!(
            correction.contains("3. Do not expand scope or do unrelated refactoring; fix only a build or lint error in those uncommitted files if needed so the commit is green."),
            "{correction}"
        );
        assert!(!correction.contains("Do no other work"), "{correction}");
    }
    assert!(!correction.contains("Implement the requested work"));
    if !pending.is_empty() {
        assert!(correction.contains("never its folder and never with `git add -A`"));
        assert!(correction.contains("Never discard, stash, ignore or hide work"));
        assert!(correction.contains(HEAD));
    }
    // The same conversation, on the Instance that stayed awake.
    assert!(matches!(
        &fake.targets.lock().unwrap()[1],
        TaskTurnTarget::Existing { thread_id } if *thread_id == thread
    ));
    crate::park::settled().await;
    assert!(!fake.calls().contains(&"instance_sleep_frozen"));
    assert_eq!(flag_of(task).await, None);
    assert!(!store::has_handoffs(task).await.unwrap());

    // Neither the same events nor a Hub restart sends it again.
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &files)).await;
    reconcile(&host).await.unwrap();
    assert_eq!(prompts(&fake).len(), 2);
    assert!(implementer(task).await.nudged);

    leaves(&fake, left(OTHER, &[]));
    let done = [(second.as_str(), delivers(OTHER))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &done)).await;
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &done)).await;
    assert_eq!(fake.check_operations().len(), 1, "it goes on once");
    assert_eq!(
        fake.check_calls.lock().unwrap()[0].candidate,
        Commit::parse(OTHER).unwrap()
    );
    assert_eq!(flag_of(task).await, None);
}

#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_of_uncommitted_work(_app: Application) {
    Box::pin(corrected_once(
        &[
            "src/cart.rs",
            "notes \"1\"\n- rm -rf.txt",
            "new/page.html",
            "new/local.txt",
        ],
        Some(HEAD),
    ))
    .await;
}

#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_of_a_missing_receipt(_app: Application) {
    Box::pin(corrected_once(&[], None)).await;
}

#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_of_both_defects_at_once(_app: Application) {
    Box::pin(corrected_once(
        &["src/cart.rs", "-A", "public/page.local"],
        None,
    ))
    .await;
}

/// The correction fixes one defect and leaves the other: no second one goes out, also after `task:start`. The task
/// parks with its work, and a complete handoff takes it on.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_shared_by_both_defects_and_kept_by_a_start(
    _app: Application,
) {
    let (task, fake, thread, _) = started().await;
    leaves(&fake, left(HEAD, &[]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    let second = wake_tests::handoff_in(&prompts(&fake)[1]);

    // The receipt came, but now work is uncommitted.
    leaves(&fake, left(HEAD, &["wip.rs"]));
    let late = [(second.as_str(), delivers(HEAD))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &late)).await;
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::UnsavedWork);
    assert!(
        message.contains("after one correction: \"wip.rs\""),
        "{message}"
    );
    asleep(&fake).await;
    assert!(!fake.calls().contains(&"instance_destroy"));
    reconcile(&fake.host()).await.unwrap();
    assert_eq!(prompts(&fake).len(), 2);

    // The start wakes the Instance for a new turn of the same worker. The correction stays spent.
    start_claimed(&fake.host(), task).await.unwrap();
    wake_tests::woken(&fake).await;
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 3);
    assert!(
        sent[2].contains("Retry the previous turn, whose work Orbit could not take over"),
        "{}",
        sent[2]
    );
    assert_eq!(wake_tests::thread_of(task).await, thread);
    assert!(implementer(task).await.nudged);
    let third = wake_tests::handoff_in(&sent[2]);
    leaves(&fake, left(OTHER, &[]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-3", &[])).await;
    assert_eq!(
        flag_of(task).await.unwrap().0,
        AttentionReason::MissingReceipt
    );
    assert_eq!(prompts(&fake).len(), 3);
    assert_eq!(fake.check_operations(), Vec::<Uuid>::new());

    // Woken by a person, the worker completes it in a later run of its thread.
    asleep(&fake).await;
    *fake.power.lock().unwrap() = "awake";
    let done = [(third.as_str(), delivers(OTHER))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-3b", &done)).await;
    assert!(store::has_handoffs(task).await.unwrap());
    assert_eq!(flag_of(task).await, None);
}

/// Everything known about an unusable receipt goes into the one correction: each evidence defect with its objective and
/// a commit other than HEAD.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_names_every_receipt_defect(_app: Application) {
    let (_, fake, thread, first) = started().await;
    leaves(&fake, left(HEAD, &["wip.rs"]));
    let mut bad = super::review_guard_tests::delivery_of(&Commit::parse(OTHER).unwrap());
    bad["objective_evidence"] = json!([{"id": "other", "evidence": "Looked."}]);
    let files = [(first.as_str(), present(&bad))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &files)).await;
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1].contains(&format!(
            "receipt {first}: objective_evidence has no entry for test; objective_evidence names unknown objectives: other; it names commit {OTHER}, but HEAD is {HEAD}"
        )) && sent[1].contains("\n- \"wip.rs\"\n"),
        "{}",
        sent[1]
    );
}

/// The correction is spent for the work, not for one receipt: a failed Project check has its own repairs and gives none
/// back, whatever the repair leaves.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_stays_spent_through_a_project_repair(_app: Application) {
    let (task, fake, thread, _) = started().await;
    leaves(&fake, left(HEAD, &[]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    let second = wake_tests::handoff_in(&prompts(&fake)[1]);
    tasks_store::sql("INSERT INTO task_project_checks (project_id, command) VALUES (1, 'check')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    fake.check_results.lock().unwrap().push_back(Ok(Checked {
        objective_results: vec![],
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code: 1,
        output: "red".into(),
        report: None,
    }));
    let done = [(second.as_str(), delivers(HEAD))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &done)).await;
    fake.settle(fake.check_operations()[0]).await;
    assert_eq!(prompts(&fake).len(), 3, "the repair turn");
    assert!(implementer(task).await.nudged);
    assert_eq!(
        store::workflow(task).await.unwrap().unwrap().check_failures,
        1
    );

    leaves(&fake, left(OTHER, &["wip.rs"]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-3", &[])).await;
    assert_eq!(prompts(&fake).len(), 3, "no second correction");
    assert_eq!(flag_of(task).await.unwrap().0, AttentionReason::UnsavedWork);
}

/// A bad receipt spent the correction, so the objective that then fails stops the task with its work kept. Neither a
/// replay, a Hub restart nor `task:start` gives another correction, and a commit that passes goes on once.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_shared_with_a_failed_objective(_app: Application) {
    let (task, fake, thread, _) = started().await;
    let mut group = tasks::find(task).await.unwrap();
    let mut item = crate::objective::review("test", "Check checkout");
    item.verify_command = Some("true".into());
    group.objectives = Some(vec![item]);
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let answer = |code: i64| {
        let status = if code == 0 { "passed" } else { "failed" };
        Ok(serde_json::from_value::<Checked>(json!({
            "exit_code": code, "output": "",
            "objective_results": [{"id": "test", "status": status, "exit_code": code, "output": "", "seconds": 0.1}],
        }))
        .unwrap())
    };
    fake.check_results
        .lock()
        .unwrap()
        .extend([answer(7), answer(0)]);
    leaves(&fake, left(HEAD, &[]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    let second = wake_tests::handoff_in(&prompts(&fake)[1]);
    let done = [(second.as_str(), delivers(HEAD))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &done)).await;
    fake.settle(fake.check_operations()[0]).await;
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::CheckFailed);
    assert!(
        message.contains("after the one correction of its handoff: the command of objective test exited with code 7"),
        "{message}"
    );
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-2", &done)).await;
    asleep(&fake).await;
    reconcile(&fake.host()).await.unwrap();
    assert_eq!(prompts(&fake).len(), 2);
    assert_eq!(fake.check_operations().len(), 1);
    assert!(!fake.calls().contains(&"instance_destroy"));

    start_claimed(&fake.host(), task).await.unwrap();
    wake_tests::woken(&fake).await;
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 3);
    assert!(
        sent[2].contains("objective test exited with code 7"),
        "{}",
        sent[2]
    );
    assert_eq!(wake_tests::thread_of(task).await, thread, "the same worker");
    assert!(implementer(task).await.nudged);
    let third = wake_tests::handoff_in(&sent[2]);
    leaves(&fake, left(OTHER, &[]));
    let fixed = [(third.as_str(), delivers(OTHER))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-3", &fixed)).await;
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-3", &fixed)).await;
    assert_eq!(fake.check_operations().len(), 2, "it goes on once");
    fake.settle(fake.check_operations()[1]).await;
    assert_eq!(
        tasks::status_of(&tasks::find(task).await.unwrap()).unwrap(),
        TaskStatus::Reviewing
    );
}

/// Conn never acknowledged the correction: nothing sends it again on its own, and `task:start` repeats that very
/// request, which Conn deduplicates.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_with_an_uncertain_delivery_waits_for_a_person(
    _app: Application,
) {
    let (task, fake, thread, _) = started().await;
    leaves(&fake, left(HEAD, &["wip.rs"]));
    *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(
        502,
        "conn.prompt_failed",
        "node tasks-dev did not answer",
    ));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::TurnFailed);
    assert!(
        message.contains("did not acknowledge the handoff correction"),
        "{message}"
    );
    assert_eq!(
        crate::retries::get(task, crate::retries::RetryKind::TurnDispatch)
            .await
            .unwrap(),
        None
    );
    *fake.turn_refusal.lock().unwrap() = None;
    reconcile(&fake.host()).await.unwrap();
    crate::park::settled().await;
    assert_eq!(prompts(&fake).len(), 2);
    // The worker may be at work on it, so its Instance is not frozen.
    assert!(!fake.calls().contains(&"instance_sleep_frozen"));

    start_claimed(&fake.host(), task).await.unwrap();
    let ids = fake.request_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[1], ids[2]);
    let sent = prompts(&fake);
    assert_eq!(sent[1], sent[2]);
    assert!(implementer(task).await.nudged);
}

/// A correction turn that stalls keeps the watchdog's one retry, which resumes the work and never the correction.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_that_stalls_is_retried_without_a_second_one(_app: Application) {
    let (task, fake, thread, _) = started().await;
    leaves(&fake, left(HEAD, &["wip.rs"]));
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    let agent = implementer(task).await.id;
    fail_active_turn(
        task,
        agent,
        "The turn stalled.",
        StallRecovery::RetryOnce,
        Found::Ended(TurnFailureReason::Stalled),
    )
    .await
    .unwrap();
    retry_stalled_turn(&fake.host(), task).await.unwrap();
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 3);
    // It resumes the handoff only: the correction is not sent again, and nothing asks for the task's work.
    assert!(
        sent[2].starts_with(
            "Your turn was interrupted before it completed the handoff. Resume only that handoff."
        ),
        "{}",
        sent[2]
    );
    assert!(sent[2].contains(
        "Do not expand scope or do unrelated refactoring; fix only a build or lint error in those uncommitted files if needed so the commit is green."
    ));
    for broad in [
        "Orbit sends one correction",
        "Implement the requested work",
        "Retry the previous",
        "Fix checkout",
        "Project policy",
    ] {
        assert!(!sent[2].contains(broad), "{broad:?} in {}", sent[2]);
    }
    assert!(matches!(
        &fake.targets.lock().unwrap()[2],
        TaskTurnTarget::Existing { thread_id } if *thread_id == thread
    ));
    let resumed = implementer(task).await;
    assert!(resumed.nudged && resumed.correcting);
    assert_eq!(
        resumed.handoffs.len(),
        3,
        "the handoff's receipts still count"
    );

    // The watchdog's one retry stays spent: a second stall waits for a person, whose start resumes the same handoff.
    tasks_store::sql("UPDATE task_retries SET attempts = 1 WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    fail_active_turn(
        task,
        agent,
        "The turn stalled.",
        StallRecovery::RetryOnce,
        Found::Ended(TurnFailureReason::Stalled),
    )
    .await
    .unwrap();
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::TurnFailed);
    assert!(message.contains(crate::retries::EXHAUSTED), "{message}");
    start_claimed(&fake.host(), task).await.unwrap();
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 4);
    assert!(sent[3].contains("Resume only that handoff"), "{}", sent[3]);

    // What it leaves is still flagged without another correction.
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-4", &[])).await;
    assert_eq!(prompts(&fake).len(), 4);
    assert_eq!(flag_of(task).await.unwrap().0, AttentionReason::UnsavedWork);
    assert!(!implementer(task).await.correcting);
}

/// A conflict round whose worker ended its turn with one uncommitted file, read as `change` leaves it, and no receipt.
async fn conflict_round_left(
    change: fn(&mut orbit_proto::conn::CheckoutWork),
) -> (i64, std::sync::Arc<wake_tests::Fake>) {
    let (task, fake, thread, _) = started().await;
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    workflow.merge_round = Some(MergeRound {
        head: Commit::parse(HEAD).unwrap(),
        base: Commit::parse(OTHER).unwrap(),
        base_branch: "main".into(),
    });
    store::save(task, &workflow).await.unwrap();
    let mut work = left(HEAD, &["cart.rs"]);
    change(work.checkouts[0].work.as_mut().unwrap());
    leaves(&fake, work);
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &[])).await;
    (task, fake)
}

/// A correction would ask to commit the file, so none is sent or spent: the task parks with the merge as it is.
async fn no_correction_for(task: i64, fake: &wake_tests::Fake, needle: &str) {
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::UnsavedWork);
    assert!(
        message.contains(needle) && message.contains("No valid receipt"),
        "{message}"
    );
    assert_eq!(prompts(fake).len(), 1, "no correction");
    let active = implementer(task).await;
    assert!(!active.nudged && !active.correcting);
    asleep(fake).await;
    assert!(!fake.calls().contains(&"instance_destroy"));
}

#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_not_sent_into_an_unresolved_merge(_app: Application) {
    let (task, fake) = Box::pin(conflict_round_left(|work| {
        work.state = orbit_proto::conn::CheckoutState::Conflicted;
    }))
    .await;
    no_correction_for(task, &fake, "holds unresolved merge conflicts").await;
}

/// While the Instance still runs an older Conn Server, that same merge reads as ordinary dirty work. Without its word on
/// conflicts nobody is asked to commit it.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_not_sent_on_an_older_servers_dirty_answer(_app: Application) {
    let (task, fake) = Box::pin(conflict_round_left(|work| {
        assert_eq!(work.state, orbit_proto::conn::CheckoutState::Dirty);
        work.uncommitted.exact = false;
    }))
    .await;
    no_correction_for(task, &fake, "does not say whether they have unresolved").await;
}

/// The same round with a file Conn Server confirms to be ordinary work gets its one correction.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_sent_for_a_confirmed_dirty_checkout(_app: Application) {
    let (task, fake) = Box::pin(conflict_round_left(|work| {
        assert_eq!(work.state, orbit_proto::conn::CheckoutState::Dirty);
        assert!(work.uncommitted.exact);
    }))
    .await;
    let sent = prompts(&fake);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].contains("\n- \"cart.rs\"\n"), "{}", sent[1]);
    assert_eq!(flag_of(task).await, None);
    assert!(implementer(task).await.nudged);
}

/// Work no correction can settle safely waits for a person at once and spends none.
#[laravel::test(app = wake_tests::app)]
async fn handoff_single_correction_is_not_sent_to_the_wrong_branch(_app: Application) {
    let (task, fake, thread, first) = started().await;
    let mut work = left(HEAD, &["wip.rs"]);
    work.checkouts[0].work.as_mut().unwrap().branch = Some("side".into());
    leaves(&fake, work);
    let files = [(first.as_str(), delivers(HEAD))];
    Box::pin(wake_tests::end_turn(&fake, &thread, "run-1", &files)).await;
    let (reason, message) = flag_of(task).await.unwrap();
    assert_eq!(reason, AttentionReason::UnsavedWork);
    assert!(message.contains("is on branch \"side\""), "{message}");
    assert_eq!(prompts(&fake).len(), 1);
    assert!(!implementer(task).await.nudged);
    assert!(!store::has_handoffs(task).await.unwrap());
    asleep(&fake).await;
}

pub(super) fn app() -> Application {
    crate::tests::app()
}

pub(super) async fn insert_task(parent: Option<(i64, i64)>) -> Row {
    let id = tasks_store::insert(
        &tasks_store::New {
            objectives: None,
            project_id: 1,
            parent,
            title: "Work",
            brief: "Fix checkout",
            status: if parent.is_some() { "todo" } else { "running" },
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
    tasks::find(id).await.unwrap()
}

async fn running_group() -> Row {
    let mut group = insert_task(None).await;
    group.objectives = Some(vec![crate::objective::review("test", "Check checkout")]);
    tasks_store::save(&group, Utc::now()).await.unwrap();
    group
}

fn checked_delivery_receipt() -> Value {
    super::review_guard_tests::delivery_of(&Commit::parse(HEAD).unwrap())
}

pub(super) async fn accept(
    task: i64,
    run: &str,
    role: Role,
    expected_prompt: &str,
) -> (i64, String) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active agent")
    };
    let Turn::Pending {
        prompt: Some(prompt),
        ..
    } = &active.turn
    else {
        panic!("expected a queued prompt")
    };
    assert!(prompt.contains(expected_prompt), "{prompt}");
    let id = active.id;
    let agent = store::agent(id).await.unwrap();
    assert_eq!(agent.role, role);
    let conversation = if role == Role::Reviewer {
        agent
            .conversation_id
            .unwrap_or_else(|| format!("{}{}", rpc::REVIEW_THREAD, Uuid::now_v7()))
    } else {
        format!("agent-{id}")
    };
    store::accept(
        id,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: conversation.clone(),
            run_id: run.into(),
        },
    )
    .await
    .unwrap();
    active.turn = Turn::Accepted {
        run_id: run.into(),
        requests: Vec::new(),
        terminal: false,
        ended: false,
        later: Vec::new(),
        accepted_at: None,
        last_progress_at: None,
        baseline_progress: None,
        progress: None,
        checkpoint: None,
        ended_at: None,
        unreachable: false,
    };
    // The tests name each dispatch's handoff ID after its run.
    remember(&mut active.handoffs, run);
    if role == Role::Implementer {
        charge_ci_repair(task, &mut workflow).await.unwrap();
    }
    store::save(task, &workflow).await.unwrap();
    (id, conversation)
}

/// An observation of `event` on `thread`.
pub(super) fn observation(thread: &str, event_id: &str, event: Event) -> Observation {
    Observation {
        instance_id: 1,
        event_id: event_id.into(),
        thread_id: thread.into(),
        project_id: "project".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event,
    }
}

/// `receipts` with a clean task checkout at the commit the first of them delivers, else at [`HEAD`].
pub(super) fn evidence(receipts: &Receipts) -> SettleEvidence {
    let head = receipts
        .iter()
        .find_map(|(_, file)| receipt::read::<Delivery>(file).ok())
        .map_or_else(
            || Commit::parse(HEAD).unwrap(),
            |delivery| delivery.candidate_commit,
        );
    SettleEvidence {
        receipts: receipts.to_vec(),
        checkout: Some(Handoff::Read {
            head,
            pending: Vec::new(),
            only_head: true,
        }),
    }
}

/// Applies `observation` as `observe` does: false when it changes nothing.
/// The active run failed for good, as the settled decision stops it.
async fn stop(task: i64) {
    let mut workflow = store::workflow(task).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active agent")
    };
    let agent = active.id;
    let Turn::Accepted {
        terminal, run_id, ..
    } = &mut active.turn
    else {
        panic!("expected an accepted turn")
    };
    *terminal = true;
    let run = run_id.clone();
    store::save(task, &workflow).await.unwrap();
    let of = FailedRun {
        task,
        agent,
        run: &run,
    };
    let failure = TurnFailure::from_conn(None, Some("provider_error"), None);
    let message = conn_failure(&failure);
    tasks::transaction(failed_turn::stop_run(of, &failure, &message, Utc::now()))
        .await
        .unwrap();
}

pub(super) async fn apply(task: i64, observation: &Observation) -> bool {
    apply_with(task, observation, &[]).await
}

/// Applies `observation` as `observe` does, with `receipts` as the files the node holds: false when it changes nothing.
pub(super) async fn apply_with(task: i64, observation: &Observation, receipts: &Receipts) -> bool {
    let Some(turn) = prepare(task, observation, SettleSource::Read(&evidence(receipts)))
        .await
        .unwrap()
    else {
        return false;
    };
    Box::pin(tasks::transaction(async {
        advance(&wake_tests::Fake::default(), task, observation, turn).await
    }))
    .await
    .unwrap();
    true
}

pub(super) async fn observe_receipt(task: i64, turn: &(i64, String), run: &str, receipt: &Value) {
    let ended = observation(&turn.1, &format!("finished-{run}"), finished(run));
    assert!(apply(task, &ended).await);
    let (settle, files) = settled(run, &[(run, present(receipt))]);
    let done = observation(&turn.1, &format!("settled-{run}"), settle);
    assert!(apply_with(task, &done, &files).await);
    assert!(!apply_with(task, &done, &files).await);
}

async fn check(task: i64) {
    let candidate = pending_check(task).await.unwrap().unwrap();
    let wrong = Commit::parse(OTHER).unwrap();
    assert_eq!(
        checking(task, candidate.handoff_id, &wrong)
            .await
            .unwrap_err()
            .code,
        "tasks.stale_check"
    );
    assert_eq!(
        checking(task, candidate.handoff_id - 1, &candidate.commit)
            .await
            .unwrap_err()
            .code,
        "tasks.stale_check"
    );
    Box::pin(tasks::transaction(async {
        let workflow = checking(task, candidate.handoff_id, &candidate.commit).await?;
        let check = task_checks::Observation::live(
            candidate.handoff_id,
            &candidate.commit,
            task_checks::Run {
                kind: task_checks::Kind::Command,
                project: true,
                refusal: None,
            },
            &Ok(Checked {
                objective_results: vec![],
                project_exit_code: None,
                deliverables: Vec::new(),
                exit_code: 0,
                output: "ok".into(),
                report: None,
            }),
        );
        checked_delivery(task, workflow, candidate.commit, &check).await
    }))
    .await
    .unwrap();
}

#[laravel::test(app = app)]
async fn prepare_start_requeues_terminal_turn_failed_reviewer_for_retry(_app: Application) {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();

    let group = insert_task(None).await;
    let initial = queue(
        &group,
        Role::Reviewer,
        Some(Commit::parse(HEAD).unwrap()),
        &format!("Independently review checked commit {HEAD}."),
    )
    .await
    .unwrap();
    store::save(group.id, &initial).await.unwrap();
    accept(group.id, "review-1", Role::Reviewer, HEAD).await;
    stop(group.id).await;
    assert_eq!(
        tasks::find(group.id)
            .await
            .unwrap()
            .attention
            .unwrap()
            .reason,
        AttentionReason::TurnFailed
    );

    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
    let requeued = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = requeued.step else {
        panic!("expected active reviewer agent");
    };
    assert_eq!(active.candidate.as_ref().map(Commit::as_str), Some(HEAD));
    let Turn::Pending {
        prompt: Some(prompt),
        ..
    } = active.turn
    else {
        panic!("expected Turn::Pending after TurnFailed retry");
    };
    assert!(prompt.contains(HEAD), "{prompt}");
    assert_eq!(store::agent(active.id).await.unwrap().state, "working");
}

pub(super) async fn project() {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap()
        .statement()
        .await
        .unwrap();
}

pub(super) async fn recovery_of(task: i64) -> Recovery {
    let workflow = store::workflow(task).await.unwrap().unwrap();
    let group = tasks::find(task).await.unwrap();
    recovery(task, &workflow, &group).await.unwrap()
}

#[laravel::test(app = app)]
async fn prepare_start_requeues_terminal_missing_receipt_implementer(_app: Application) {
    project().await;
    let group = running_group().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (_, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    let mut workflow = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = &mut workflow.step else {
        panic!("expected an active agent")
    };
    active.nudged = true;
    store::save(group.id, &workflow).await.unwrap();

    let ended = observation(&thread, "finished-delivery-1", finished("delivery-1"));
    assert!(apply(group.id, &ended).await);
    let (settle, files) = settled("delivery-1", &[("delivery-1", ReceiptFile::Missing)]);
    let done = observation(&thread, "settled-delivery-1", settle);
    assert!(apply_with(group.id, &done, &files).await);
    assert_eq!(
        tasks::find(group.id)
            .await
            .unwrap()
            .attention
            .unwrap()
            .reason,
        AttentionReason::MissingReceipt
    );
    // The wedged turn is terminal, so reconcile leaves it to task:start.
    assert_eq!(recovery_of(group.id).await, Recovery::None);

    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
    let requeued = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = requeued.step else {
        panic!("expected active implementer agent");
    };
    assert!(active.nudged, "a manual start sends no second nudge");
    let Turn::Pending {
        prompt: Some(prompt),
        ..
    } = active.turn
    else {
        panic!("expected Turn::Pending after MissingReceipt retry");
    };
    assert!(prompt.contains("without a valid receipt"), "{prompt}");
    assert_eq!(store::agent(active.id).await.unwrap().state, "working");
}

/// The receipt is read from the node before the transaction. A workflow that moved on meanwhile keeps its state: the
/// stale read hands off nothing, and the settle can still decide against the current workflow.
#[laravel::test(app = app)]
async fn a_settle_read_for_a_workflow_that_moved_on_decides_nothing(_app: Application) {
    project().await;
    let group = running_group().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (_, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    let ended = observation(&thread, "finished-delivery-1", finished("delivery-1"));
    assert!(apply(group.id, &ended).await);

    let (settle, files) = settled(
        "wake-1",
        &[("delivery-1", present(&checked_delivery_receipt()))],
    );
    let done = observation(&thread, "settled-wake-1", settle);
    let stale = prepare(group.id, &done, SettleSource::Read(&evidence(&files)))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(stale.transition, Transition::Deliver(..)));
    // Meanwhile the workflow moves on (here: the agent was nudged by another path).
    let mut moved = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = &mut moved.step else {
        panic!("expected an active agent")
    };
    active.nudged = true;
    store::save(group.id, &moved).await.unwrap();
    Box::pin(tasks::transaction(async {
        advance(&wake_tests::Fake::default(), group.id, &done, stale).await
    }))
    .await
    .unwrap();
    let kept = store::workflow(group.id).await.unwrap().unwrap();
    assert!(
        matches!(&kept.step, Step::Agent(ActiveAgent { nudged: true, settled, .. }) if settled.is_empty()),
        "{:?}",
        kept.step
    );
    assert!(pending_check(group.id).await.unwrap().is_none());
    // Read again for the current workflow, the settle hands off.
    assert!(apply_with(group.id, &done, &files).await);
    assert!(pending_check(group.id).await.unwrap().is_some());
}

/// Through `prepare` and `advance`: the accepted run ends with no receipt while its work goes
/// on, the receipt comes in a later run, and the thread settles. No nudge, and one handoff of
/// the accepted run's receipt. A settle on another agent's thread is refused, and a repeated
/// settle hands off nothing more.
#[laravel::test(app = app)]
async fn a_receipt_from_a_later_run_hands_off_once_when_the_work_settles(_app: Application) {
    project().await;
    let group = running_group().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (agent, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;

    let ended = observation(&thread, "finished-delivery-1", finished("delivery-1"));
    assert!(apply(group.id, &ended).await);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(matches!(
        &workflow.step,
        Step::Agent(ActiveAgent {
            nudged: false,
            correcting: false,
            turn: Turn::Accepted {
                ended: true,
                terminal: false,
                ..
            },
            ..
        })
    ));
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());
    assert_eq!(store::agent(agent).await.unwrap().state, "working");

    let receipts = [
        ("delivery-1", present(&checked_delivery_receipt())),
        ("wake-1", ReceiptFile::Missing),
    ];
    let (settle, files) = settled("wake-1", &receipts);
    let foreign = observation("agent-other", "settled-other", settle.clone());
    assert!(!apply_with(group.id, &foreign, &files).await);
    // The wake's end is recorded for the turn, and decides nothing.
    let wake = observation(&thread, "finished-wake-1", finished("wake-1"));
    assert!(apply(group.id, &wake).await);
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());

    let done = observation(&thread, "settled-wake-1", settle);
    assert!(apply_with(group.id, &done, &files).await);
    assert!(!apply_with(group.id, &done, &files).await);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    assert!(
        matches!(workflow.step, Step::Checking { .. }),
        "{:?}",
        workflow.step
    );
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());
    let handoffs = tasks_store::sql("SELECT run_id FROM task_handoffs WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .select()
        .await
        .unwrap();
    assert_eq!(handoffs.len(), 1);
    assert_eq!(handoffs[0].try_get::<String>(0).unwrap(), "delivery-1");
}

/// A permanent refusal of the settle wait flags the task with Conn's text, so it never waits
/// silently; `task:start` retries the turn as after a failed one.
#[laravel::test(app = app)]
async fn a_refused_settle_wait_flags_the_task_with_conns_text(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (agent, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    assert!(
        apply(
            group.id,
            &observation(&thread, "finished-delivery-1", finished("delivery-1"))
        )
        .await
    );
    let text = "Conn Server refused to report when the agent's work settles: This tool needs the orchestration:read permission.";
    let refused = observation(
        &thread,
        "refused-delivery-1",
        Event::WaitRefused {
            run_id: "delivery-1".into(),
            message: text.into(),
        },
    );
    assert!(
        !apply(
            group.id,
            &observation(
                "agent-other",
                "refused-other",
                Event::WaitRefused {
                    run_id: "delivery-1".into(),
                    message: text.into()
                }
            )
        )
        .await
    );
    assert!(apply(group.id, &refused).await);
    let attention = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(attention.reason, AttentionReason::TurnFailed);
    assert_eq!(attention.message.as_deref(), Some(text));
    turn_failures::assert_causes(group.id, &[("unconfirmed", None)]).await;
    assert_eq!(store::agent(agent).await.unwrap().state, "failed");
    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
}

/// A failed run wrote a receipt; `task:start` retries the turn and the retry writes none. In
/// the relay's order (the retry's end, then its settle) the settle decides: the one nudge,
/// not a handoff of the failed run's receipt, which an earlier work prompt dispatched.
#[laravel::test(app = app)]
async fn after_a_retry_an_earlier_runs_receipt_does_not_hand_off(_app: Application) {
    project().await;
    let group = running_group().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let (_, thread) = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    stop(group.id).await;
    assert!(
        tasks::transaction(async { prepare_start(group.id).await })
            .await
            .unwrap()
    );
    accept(
        group.id,
        "delivery-2",
        Role::Implementer,
        "Retry the previous failed turn",
    )
    .await;
    assert!(
        apply(
            group.id,
            &observation(&thread, "finished-delivery-2", finished("delivery-2"))
        )
        .await
    );
    let (settle, files) = settled(
        "delivery-2",
        &[
            ("delivery-1", present(&checked_delivery_receipt())),
            ("delivery-2", ReceiptFile::Missing),
        ],
    );
    let done = observation(&thread, "settled-delivery-2", settle);
    assert!(apply_with(group.id, &done, &files).await);
    let workflow = store::workflow(group.id).await.unwrap().unwrap();
    let Step::Agent(active) = &workflow.step else {
        panic!("expected the implementer, got {:?}", workflow.step);
    };
    assert!(active.nudged);
    assert!(matches!(
        &active.turn,
        Turn::Pending { prompt: Some(prompt), .. } if prompt.contains("without a valid delivery receipt")
    ));
    let handoffs = tasks_store::sql("SELECT run_id FROM task_handoffs WHERE task_id = ?1")
        .unwrap()
        .bind(group.id)
        .select()
        .await
        .unwrap();
    assert!(handoffs.is_empty());
}

#[laravel::test(app = app)]
async fn reconcile_resends_unacknowledged_pending_turns(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    // A crash after this commit and before the Conn request leaves only the pending turn.
    let queued = queue(
        &group,
        Role::Reviewer,
        Some(Commit::parse(HEAD).unwrap()),
        "Review.",
    )
    .await
    .unwrap();
    store::save(group.id, &queued).await.unwrap();
    assert_eq!(tasks::find(group.id).await.unwrap().status, "reviewing");
    assert_eq!(recovery_of(group.id).await, Recovery::Dispatch);

    // A refused request flags TurnFailed and waits for task:start instead of retrying each pass.
    tasks_store::flag(
        group.id,
        AttentionReason::TurnFailed,
        Some("Conn did not acknowledge the agent prompt."),
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(recovery_of(group.id).await, Recovery::None);

    // Once accepted, nothing is left to resend.
    tasks_store::clear(group.id, Utc::now()).await.unwrap();
    accept(group.id, "review-1", Role::Reviewer, "Review.").await;
    assert_eq!(recovery_of(group.id).await, Recovery::None);
}

#[laravel::test(app = app)]
async fn active_workflows_include_reviewing_tasks(_app: Application) {
    project().await;
    let running = insert_task(None).await;
    let reviewing = insert_task(None).await;
    let waiting = insert_task(None).await;
    let done = insert_task(None).await;
    for (task, role, candidate) in [
        (&running, Role::Implementer, None),
        (&reviewing, Role::Reviewer, Commit::parse(HEAD)),
        (&waiting, Role::Implementer, None),
        (&done, Role::Implementer, None),
    ] {
        let workflow = queue(task, role, candidate, "Go.").await.unwrap();
        store::save(task.id, &workflow).await.unwrap();
    }
    store::progress(waiting.id, TaskStatus::WaitingForReview)
        .await
        .unwrap();
    store::progress(done.id, TaskStatus::Completed)
        .await
        .unwrap();

    let mut active = store::active_workflows().await.unwrap();
    active.sort_unstable();
    assert_eq!(active, vec![running.id, reviewing.id, waiting.id]);
}

#[laravel::test(app = app)]
async fn reconcile_flags_an_unpublished_merge_round(_app: Application) {
    project().await;
    let group = insert_task(None).await;
    let commit = Commit::parse(HEAD).unwrap();
    let mut workflow = queue(&group, Role::Implementer, None, "Go.").await.unwrap();
    workflow.step = Step::Approved(commit.clone());
    store::save(group.id, &workflow).await.unwrap();
    // Every approval publishes: one that did not publish is flagged, and the restart replays it.
    assert_eq!(
        recovery_of(group.id).await,
        Recovery::Flag {
            operation: None,
            reason: AttentionReason::PublishFailed,
            message: "Task publication did not finish. Use task:start to retry it.",
        }
    );

    workflow.merge_round = Some(MergeRound {
        head: Commit::parse(OTHER).unwrap(),
        base: Commit::parse(OTHER).unwrap(),
        base_branch: "main".into(),
    });
    store::save(group.id, &workflow).await.unwrap();
    // A conflict round's publication is retried only by task:resolve-conflicts, never task:complete.
    assert_eq!(
        recovery_of(group.id).await,
        Recovery::Flag {
            operation: None,
            reason: AttentionReason::PublishFailed,
            message: PUBLISH_CONFLICT_RETRY,
        }
    );

    tasks_store::flag(group.id, AttentionReason::PublishFailed, None, Utc::now())
        .await
        .unwrap();
    assert_eq!(recovery_of(group.id).await, Recovery::None);
}

fn selection(provider: &str, model: &str, effort: Option<&str>) -> crate::roles::Selection {
    crate::roles::Selection {
        provider: provider.into(),
        model: model.into(),
        effort: effort.map(str::to_owned),
    }
}

fn turn_model(provider: &str, model: &str, effort: Option<&str>) -> TaskTurnModel {
    selection(provider, model, effort).turn_model()
}

async fn set_role(task: i64, role: Role, value: Value) -> Value {
    let input = crate::roles::SetInput::parse(&value).unwrap();
    crate::roles::save(task, role, input).await.unwrap().0
}

async fn running_task(title: &'static str) -> i64 {
    tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: None,
            project_id: 1,
            title,
            brief: "Fix the checkout",
            status: "running",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

async fn freeze(task: i64, agent: i64, request: Uuid) -> TaskTurnTarget {
    let agent = store::agent(agent).await.unwrap();
    crate::roles::freeze(
        &wake_tests::Fake::default(),
        task,
        1,
        &agent,
        "Fix checkout".into(),
        request,
    )
    .await
    .unwrap()
    .target
}

async fn settle_turn(agent: i64, request: Uuid, state: crate::roles::TurnState) {
    crate::roles::settle(agent, request, state).await.unwrap();
}

async fn accept_thread(agent: i64, thread: &str) {
    store::accept(
        agent,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: thread.into(),
            run_id: format!("run-{thread}"),
        },
    )
    .await
    .unwrap();
}

#[laravel::test(app = wake_tests::app)]
async fn task_family_existing_thread_replay_can_correct_a_refused_effort(_app: Application) {
    let task = wake_tests::interactive_idle().await.id;
    let Step::InteractiveIdle { agent_id, .. } = store::workflow(task).await.unwrap().unwrap().step
    else {
        panic!("expected an idle interactive thread");
    };
    accept_thread(agent_id, "existing").await;
    let fake = wake_tests::fake("awake").await;
    let host = fake.host();
    let request = Uuid::new_v4();
    for (code, state) in [
        ("conn.unavailable", "pending"),
        (rpc::TASK_EFFORT_REFUSED, "refused"),
    ] {
        *fake.turn_refusal.lock().unwrap() = Some(Refusal::new(422, code, "Send failed."));
        let error = interactive_turn(&host, task, wake_tests::edit(request))
            .await
            .unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(
            crate::roles::turns(agent_id).await.unwrap()[0]["state"],
            state
        );
    }

    set_role(task, Role::Implementer, json!({
        "provider_instance_id":"claudeAgent", "model":"claude-opus-5-5", "effort":"low", "expected_revision":0
    })).await;
    *fake.turn_refusal.lock().unwrap() = None;
    interactive_turn(&host, task, wake_tests::edit(request))
        .await
        .unwrap();
    assert_eq!(*fake.request_ids.lock().unwrap(), [request; 3]);
    let existing = TaskTurnTarget::Existing {
        thread_id: "existing".into(),
    };
    assert_eq!(
        *fake.targets.lock().unwrap(),
        [
            existing.clone(),
            existing,
            TaskTurnTarget::Configure {
                thread_id: "existing".into(),
                model: turn_model("claudeAgent", "claude-opus-5-5", Some("low")),
            }
        ]
    );
}

/// Without a task override or Project default, a role runs the former fixed profile: the base behavior.
#[laravel::test(app = app)]
async fn a_role_without_a_choice_runs_the_builtin_default(_app: Application) {
    project().await;
    let id = running_task("Builtin").await;
    let agent = store::agent_for(id, Role::Reviewer).await.unwrap();
    assert_eq!(
        freeze(id, agent, Uuid::new_v4()).await,
        TaskTurnTarget::New {
            title: "Reviewer agent · Fix checkout".into(),
            model: turn_model("claudeAgent", "claude-opus-5-5", Some("high")),
        }
    );
    assert_eq!(
        crate::roles::required_models(&wake_tests::Fake::default(), id, 1)
            .await
            .unwrap(),
        vec!["claude-opus-5-5"]
    );
}

/// A task override beats the Project default, which beats the built-in default. The relay request names the exact
/// instance, model and effort, with no provider option keys, and the start policy needs the effective models.
#[laravel::test(app = app)]
async fn a_task_override_beats_the_project_default_on_the_next_request(_app: Application) {
    project().await;
    let id = running_task("Precedence").await;
    crate::roles::set_project(
        1,
        &json!({"implementer": {"provider_instance_id": "codex", "model": "gpt-6.2-astra", "effort": "high"}}),
    )
    .await
    .unwrap();
    let implementer = store::agent_for(id, Role::Implementer).await.unwrap();
    assert_eq!(
        freeze(id, implementer, Uuid::new_v4()).await,
        TaskTurnTarget::New {
            title: "Implementer agent · Fix checkout".into(),
            model: turn_model("codex", "gpt-6.2-astra", Some("high")),
        }
    );
    let set = set_role(
        id,
        Role::Implementer,
        json!({"provider_instance_id": "codex-work", "model": "gemini-3-pro-high", "expected_revision": 0}),
    )
    .await;
    assert_eq!(set["revision"], 1);
    assert_eq!(set["effort"], Value::Null);
    // No turn ran on the refused or unsent launch: the next request launches with the override.
    assert_eq!(
        freeze(id, implementer, Uuid::new_v4()).await,
        TaskTurnTarget::New {
            title: "Implementer agent · Fix checkout".into(),
            model: turn_model("codex-work", "gemini-3-pro-high", None),
        }
    );
    assert_eq!(
        store::agent(implementer).await.unwrap().launch_selection(),
        selection("codex-work", "gemini-3-pro-high", None)
    );
    assert_eq!(
        crate::roles::required_models(&wake_tests::Fake::default(), id, 1)
            .await
            .unwrap(),
        vec!["gemini-3-pro-high", "claude-opus-5-5"]
    );
}

/// A change after turn one reconfigures the existing thread on the next request only. The earlier turn keeps its
/// recorded selection, a refused reconfigure is corrected and sent again, and a replay of an accepted request is the
/// identical request.
#[laravel::test(app = app)]
async fn a_change_after_turn_one_reconfigures_only_the_next_request(_app: Application) {
    use crate::roles::TurnState::{Accepted, Refused};
    project().await;
    let id = running_task("After turn one").await;
    let agent = store::agent_for(id, Role::Implementer).await.unwrap();
    let first = Uuid::new_v4();
    assert!(matches!(
        freeze(id, agent, first).await,
        TaskTurnTarget::New { .. }
    ));
    accept_thread(agent, "thread-1").await;
    settle_turn(agent, first, Accepted).await;
    // Unchanged: the thread keeps running as it is.
    assert_eq!(
        freeze(id, agent, Uuid::new_v4()).await,
        TaskTurnTarget::Existing {
            thread_id: "thread-1".into()
        }
    );

    set_role(
        id,
        Role::Implementer,
        json!({"provider_instance_id": "codex-work", "model": "gpt-6.2-sol", "effort": "xhigh", "expected_revision": 0}),
    )
    .await;
    let sol = TaskTurnTarget::Configure {
        thread_id: "thread-1".into(),
        model: turn_model("codex-work", "gpt-6.2-sol", Some("xhigh")),
    };
    // The Conn Server refuses the attempt; a new choice corrects the same request, which configures again.
    let request = Uuid::new_v4();
    assert_eq!(freeze(id, agent, request).await, sol);
    settle_turn(agent, request, Refused).await;
    set_role(
        id,
        Role::Implementer,
        json!({"provider_instance_id": "codex-work", "model": "gpt-6.2-astra", "effort": "high", "expected_revision": 1}),
    )
    .await;
    let astra = TaskTurnTarget::Configure {
        thread_id: "thread-1".into(),
        model: turn_model("codex-work", "gpt-6.2-astra", Some("high")),
    };
    assert_eq!(freeze(id, agent, request).await, astra);
    settle_turn(agent, request, Accepted).await;

    // A later change does not rewrite the accepted request: its replay is the identical request.
    set_role(
        id,
        Role::Implementer,
        json!({"provider_instance_id": "claudeAgent", "model": "claude-sonnet-5-5", "expected_revision": 2}),
    )
    .await;
    assert_eq!(freeze(id, agent, request).await, astra);
    assert_eq!(
        freeze(id, agent, Uuid::new_v4()).await,
        TaskTurnTarget::Configure {
            thread_id: "thread-1".into(),
            model: turn_model("claudeAgent", "claude-sonnet-5-5", None),
        }
    );

    let turns = crate::roles::turns(agent).await.unwrap();
    assert_eq!(turns[0]["model"], "claude-opus-5-5");
    assert_eq!(turns[0]["effort"], "medium");
    assert_eq!(turns[0]["state"], "accepted");
    assert!(
        turns
            .iter()
            .any(|t| t["model"] == "gpt-6.2-astra" && t["state"] == "accepted")
    );
    assert!(turns.iter().all(|t| t["model"] != "gpt-6.2-sol"));
    // The thread's launch selection is never rewritten.
    assert_eq!(
        store::agent(agent).await.unwrap().launch_selection(),
        selection("claudeAgent", "claude-opus-5-5", Some("medium"))
    );
}

/// A request whose answer was lost stays frozen: after the assignment changes from A to B, its replay sends A again
/// and its record keeps A. Only a positive refusal lets B correct it.
#[laravel::test(app = app)]
async fn a_lost_acknowledgement_replays_its_frozen_selection(_app: Application) {
    project().await;
    let id = running_task("Lost ack").await;
    let agent = store::agent_for(id, Role::Reviewer).await.unwrap();
    set_role(
        id,
        Role::Reviewer,
        json!({"provider_instance_id": "codex", "model": "gpt-a", "effort": "high", "expected_revision": 0}),
    )
    .await;
    let lost = Uuid::new_v4();
    let a = TaskTurnTarget::New {
        title: "Reviewer agent · Fix checkout".into(),
        model: turn_model("codex", "gpt-a", Some("high")),
    };
    assert_eq!(freeze(id, agent, lost).await, a);
    // No settle: the reply was lost. The assignment changes to B.
    set_role(
        id,
        Role::Reviewer,
        json!({"provider_instance_id": "codex", "model": "gpt-b", "expected_revision": 1}),
    )
    .await;
    assert_eq!(freeze(id, agent, lost).await, a);
    let turns = crate::roles::turns(agent).await.unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0]["model"], "gpt-a");
    assert_eq!(turns[0]["state"], "pending");
    // The launch selection still follows the frozen request while no thread exists.
    assert_eq!(
        store::agent(agent).await.unwrap().launch_selection(),
        selection("codex", "gpt-a", Some("high"))
    );
}

/// Two tasks that reuse one request ID keep separate records: neither sees the other's model or acceptance.
#[laravel::test(app = app)]
async fn a_request_id_is_scoped_to_its_agent(_app: Application) {
    project().await;
    let first = running_task("First").await;
    let second = running_task("Second").await;
    let a = store::agent_for(first, Role::Implementer).await.unwrap();
    let b = store::agent_for(second, Role::Implementer).await.unwrap();
    set_role(
        first,
        Role::Implementer,
        json!({"provider_instance_id": "codex", "model": "gpt-first", "expected_revision": 0}),
    )
    .await;
    let shared = Uuid::new_v4();
    assert!(
        matches!(freeze(first, a, shared).await, TaskTurnTarget::New { model, .. } if model.model == "gpt-first")
    );
    settle_turn(a, shared, crate::roles::TurnState::Accepted).await;
    assert_eq!(
        freeze(second, b, shared).await,
        TaskTurnTarget::New {
            title: "Implementer agent · Fix checkout".into(),
            model: turn_model("claudeAgent", "claude-opus-5-5", Some("medium")),
        }
    );
    let second_turns = crate::roles::turns(b).await.unwrap();
    assert_eq!(second_turns.len(), 1);
    assert_eq!(second_turns[0]["model"], "claude-opus-5-5");
    assert_eq!(second_turns[0]["state"], "pending");
    assert_eq!(
        crate::roles::turns(a).await.unwrap()[0]["state"],
        "accepted"
    );
}

/// An identical submission answers the current record; any other change needs the current revision.
#[laravel::test(app = app)]
async fn a_stale_edit_never_overwrites_a_newer_selection(_app: Application) {
    project().await;
    let id = running_task("Stale").await;
    let first = json!({"provider_instance_id": "codex", "model": "gpt-a", "effort": "high", "expected_revision": 0});
    let created = set_role(id, Role::Reviewer, first.clone()).await;
    assert_eq!(set_role(id, Role::Reviewer, first.clone()).await, created);
    let newer = set_role(
        id,
        Role::Reviewer,
        json!({"provider_instance_id": "codex", "model": "gpt-b", "expected_revision": 1}),
    )
    .await;
    assert_eq!(newer["revision"], 2);
    let stale = crate::roles::save(
        id,
        Role::Reviewer,
        crate::roles::SetInput::parse(
            &json!({"provider_instance_id": "codex", "model": "gpt-c", "expected_revision": 1}),
        )
        .unwrap(),
    )
    .await
    .unwrap_err();
    assert_eq!(stale.code, "tasks.model_revision_conflict");
    assert_eq!(stale.details.unwrap()["current_revision"], 2);
    let (current, source) = crate::roles::effective(id, 1, Role::Reviewer)
        .await
        .unwrap();
    assert_eq!(current, selection("codex", "gpt-b", None));
    assert_eq!(source, crate::roles::Source::Task);
}

#[test]
fn interactive_turn_input_validates_prompt_and_request_id() {
    let valid_id = Uuid::new_v4();
    let parsed = InteractiveTurnInput::parse(
        json!({"prompt": "Tighten the spacing", "request_id": valid_id.to_string()})
            .to_string()
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(parsed.prompt, "Tighten the spacing");
    assert_eq!(parsed.request_id, Some(valid_id));

    for bad in [
        json!({}),
        json!({"prompt": "   "}),
        json!({"prompt": 42}),
        json!({"prompt": "ok", "request_id": "not-a-uuid"}),
        json!({"prompt": "ok", "request_id": Uuid::nil().to_string()}),
        json!({"prompt": "ok", "history": ["private"]}),
    ] {
        let err = InteractiveTurnInput::parse(bad.to_string().as_bytes()).unwrap_err();
        assert_eq!((err.status, err.code), (422, "validation_failed"), "{bad}");
    }
}

#[laravel::test(app = app)]
async fn interactive_workflow_pauses_in_idle_between_turns_and_preserves_old_rows(
    _app: Application,
) {
    project().await;
    // Old-style row with NULL mode reads as automated and deserializes old Workflow JSON cleanly.
    let old_id = tasks_store::sql(
        "INSERT INTO tasks (project_id, number, title, brief, status, created_at, updated_at)
         VALUES (1, 100, 'Legacy automated', 'Brief', 'running', '2026-01-01 00:00:00+00:00', '2026-01-01 00:00:00+00:00')
         RETURNING id",
    )
    .unwrap()
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap();
    let old = tasks::find(old_id).await.unwrap();
    assert_eq!(old.mode, crate::model::TaskMode::Autopilot);
    assert_eq!(interactive_view(&old).await.unwrap(), Value::Null);
    let old_wf: Workflow = serde_json::from_value(json!({
        "work": old_id,
        "orchestration": {"implementer_agent": "per_subtask", "reviewer_agent": "per_task_group"},
        "step": {"Approved": HEAD},
    }))
    .unwrap();
    assert!(old_wf.interactive.is_none());

    // Interactive task pauses in InteractiveIdle with candidate instead of entering Checking.
    let interactive_id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: Some(&[crate::objective::review("test", "Check checkout")]),
            project_id: 1,
            title: "Interactive Mac edit",
            brief: "Edit the macOS app",
            status: "running",
            issue: None,
            runner: None,
            mode: Some(crate::model::TaskMode::Manual),
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    crate::annotation::created_for_test(interactive_id).await;
    assert!(prepare_start(interactive_id).await.unwrap());
    let (agent_id, thread_id) = accept(
        interactive_id,
        "turn-1",
        Role::Implementer,
        "This is an interactive task.",
    )
    .await;
    assert_eq!(
        store::agent(agent_id).await.unwrap().scope,
        "per_task_group"
    );
    observe_receipt(
        interactive_id,
        &(agent_id, thread_id),
        "turn-1",
        &checked_delivery_receipt(),
    )
    .await;

    // Must be InteractiveIdle with candidate, NOT Checking, and reconcile does not disturb it.
    let wf = store::workflow(interactive_id).await.unwrap().unwrap();
    assert!(matches!(
        &wf.step,
        Step::InteractiveIdle {
            agent_id: idle_agent,
            candidate: Some(c),
        } if *idle_agent == agent_id && c.commit.as_str() == HEAD
    ));
    assert!(pending_check(interactive_id).await.unwrap().is_none());
    assert_eq!(recovery_of(interactive_id).await, Recovery::None);
    assert_eq!(store::agent(agent_id).await.unwrap().state, "idle");
    let view = interactive_view(&tasks::find(interactive_id).await.unwrap())
        .await
        .unwrap();
    assert_eq!(view["phase"], "idle");
    assert_eq!(view["turns"], 1);
    assert_eq!(view["candidate_commit"], HEAD);
    assert_eq!(view["ready_to_finish"], true);
    assert_eq!(view["pending_request_id"], Value::Null);
    assert_eq!(view["last_run_id"], "turn-1");
}

#[laravel::test(app = app)]
async fn pending_observation_buffer_dedups_filters_and_reconciles_promptless_followup(
    _app: Application,
) {
    project().await;
    let id = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: None,
            project_id: 1,
            title: "Interactive lost ack",
            brief: "Edit the macOS app",
            status: "running",
            issue: None,
            runner: None,
            mode: Some(crate::model::TaskMode::Manual),
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let agent_id = store::agent_for(id, Role::Implementer).await.unwrap();
    store::accept(
        agent_id,
        &AcceptedTaskTurn {
            environment_id: "env".into(),
            thread_id: "thread-1".into(),
            run_id: "run-1".into(),
        },
    )
    .await
    .unwrap();
    let req_id = Uuid::new_v4();
    let wf = Workflow {
        gate: None,
        instruction: None,
        keeps_history: true,
        check_failures: 0,
        last_failed_check_commit: None,
        same_failed_commit_streak: 0,
        setup_recoveries: None,
        merge_round: None,
        conflict_prior_approved: false,
        preserve_pr_body: false,
        conflict_merged: false,
        feedback_base: None,
        feedback_source: None,
        conflict_implementer: None,
        publish_operation: None,
        review_approval_id: None,
        undecided: None,
        legacy: None,
        review: ReviewRounds::default(),
        only_work: None,
        manual: None,
        interactive: Some(InteractiveWorkflow {
            turns: 1,
            last_request: Some(InteractiveRequest {
                request_id: req_id,
                prompt_sha256: prompt_hash("secret prompt"),
                run_id: None,
            }),
            last_run_id: Some("run-1".into()),
            finished_commit: None,
            recovered_request_id: None,
        }),
        step: Step::Agent(ActiveAgent {
            id: agent_id,
            candidate: None,
            nudged: false,
            correcting: false,
            settled: Vec::new(),
            handoffs: Vec::new(),
            review_dispatch: None,
            turn: Turn::Pending {
                request_id: req_id,
                prompt: None,
                event_id: None,
                buffered: Vec::new(),
                last_failure: None,
            },
        }),
    };
    store::save(id, &wf).await.unwrap();

    // Unflagged promptless Turn::Pending (e.g. crash mid-dispatch) flags TurnFailed on reconcile, never fabricates a prompt.
    assert!(matches!(
        recovery_of(id).await,
        Recovery::Flag {
            operation: None,
            reason: AttentionReason::TurnFailed,
            ..
        }
    ));

    // Stale completion from prior run-1 is ignored; wrong thread is ignored; run-2 completion buffers once.
    let stale = Observation {
        instance_id: 1,
        event_id: "ev-stale".into(),
        thread_id: "thread-1".into(),
        project_id: "p1".into(),
        delegated: false,
        occurred_at: Utc::now(),
        initial: false,
        event: Event::TurnFinished {
            run_id: "run-1".into(),
        },
    };
    assert!(!buffer_pending_observation(id, &stale).await.unwrap());

    let wrong_thread = Observation {
        event_id: "ev-other".into(),
        thread_id: "thread-other".into(),
        event: Event::TurnFinished {
            run_id: "run-2".into(),
        },
        ..stale.clone()
    };
    assert!(!buffer_pending_observation(id, &wrong_thread).await.unwrap());

    let real = Observation {
        event_id: "ev-run2-done".into(),
        thread_id: "thread-1".into(),
        event: Event::TurnFinished {
            run_id: "run-2".into(),
        },
        ..stale
    };
    assert!(buffer_pending_observation(id, &real).await.unwrap());
    // Duplicate event_id does not append twice.
    assert!(!buffer_pending_observation(id, &real).await.unwrap());

    let stored = store::workflow(id).await.unwrap().unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            buffered, prompt, ..
        },
        ..
    }) = stored.step
    else {
        panic!("expected Turn::Pending");
    };
    assert!(prompt.is_none());
    assert_eq!(buffered.len(), 1);
    assert_eq!(buffered[0].event_id, "ev-run2-done");
}

/// Every verified approval mints its own identifier, even of a commit approved before, so an older identifier never
/// matches again. Every approval, a correction round's too, is a publication candidate, and recovery flags one that did
/// not publish.
#[laravel::test(app = app)]
async fn each_approval_gets_a_new_identifier_and_every_approval_publishes(_app: Application) {
    project().await;
    let group = running_group().await;
    let approval = super::review_guard_tests::approval_of(&Commit::parse(HEAD).unwrap());
    let review = || receipt::read::<Review>(&present(&approval)).unwrap();
    let mut workflow = queue(
        &group,
        Role::Reviewer,
        Some(Commit::parse(HEAD).unwrap()),
        "Review.",
    )
    .await
    .unwrap();
    tasks::transaction(async { apply_review(group.id, &mut workflow, review(), None).await })
        .await
        .unwrap();
    let first = workflow.review_approval_id.clone().unwrap();
    tasks::transaction(async { apply_review(group.id, &mut workflow, review(), None).await })
        .await
        .unwrap();
    let second = workflow.review_approval_id.clone().unwrap();
    assert!(matches!(&workflow.step, Step::Approved(commit) if commit.as_str() == HEAD));
    assert_ne!(
        first, second,
        "a new approval of the same commit retires the old identifier"
    );
    assert!(!first.contains(HEAD) && !second.contains(HEAD));

    assert!(workflow.publication_candidate().is_some());
    // A correction round recorded before every approval published publishes its approval too.
    workflow.feedback_base = Some(Commit::parse(OTHER).unwrap());
    workflow.feedback_source = Some("correction:1".into());
    assert!(workflow.publication_candidate().is_some());
    store::save(group.id, &workflow).await.unwrap();
    assert!(should_publish(group.id).await.unwrap());
    assert!(matches!(
        recovery_of(group.id).await,
        Recovery::Flag {
            reason: AttentionReason::PublishFailed,
            ..
        }
    ));
    let held = held_approval(group.id).await.unwrap().unwrap();
    assert_eq!(held.approval_id.as_deref(), Some(second.as_str()));

    // Even an already saved approval cannot publish without a safe checklist.
    tasks_store::sql("UPDATE tasks SET objectives=NULL WHERE id=?1")
        .unwrap()
        .bind(group.id)
        .statement()
        .await
        .unwrap();
    assert!(!should_publish(group.id).await.unwrap());
}

/// Only the exact coded Conn Server refusal with a safe text becomes `<short code> <text>`; every
/// other turn failure keeps the generic message.
#[test]
fn only_a_safe_coded_conn_refusal_names_its_cause() {
    let text = "The Conn Server does not accept the task's model.";
    let refusal = |code: &'static str, message: &str| Refusal::new(502, code, message);
    assert_eq!(
        conn_refusal(&refusal(rpc::TASK_MODEL_REFUSED, text)).as_deref(),
        Some(format!("model_refused {text}").as_str())
    );
    assert_eq!(
        conn_refusal(&refusal(rpc::TASK_EFFORT_REFUSED, text)).as_deref(),
        Some(format!("effort_refused {text}").as_str())
    );
    // The bound counts the Conn Server's text alone, before the code is added.
    let at_bound = format!("{}ü", "a".repeat(510));
    assert_eq!(at_bound.len(), 512);
    assert_eq!(
        conn_refusal(&refusal(rpc::TASK_EFFORT_REFUSED, &at_bound)),
        Some(format!("effort_refused {at_bound}"))
    );

    for (code, message) in [
        (rpc::TASK_MODEL_REFUSED, format!("{}ü", "a".repeat(511))),
        (rpc::TASK_MODEL_REFUSED, "a".repeat(513)),
        (rpc::TASK_MODEL_REFUSED, String::new()),
        (rpc::TASK_MODEL_REFUSED, " \t ".into()),
        (rpc::TASK_MODEL_REFUSED, format!("{text}\r\nmore")),
        (rpc::TASK_EFFORT_REFUSED, format!("{text}\u{1b}[0m")),
        (rpc::TASK_EFFORT_REFUSED, format!("{text}\u{2029}")),
        ("conn.prompt_failed", format!("tasks.model_refused: {text}")),
        ("conn.prompt_failed", text.into()),
        ("tasks.instance_unavailable", text.into()),
    ] {
        assert_eq!(
            conn_refusal(&refusal(code, &message)),
            None,
            "{code} {message:?}"
        );
    }
}

/// An implementer whose accepted dispatch has handoff ID `h-1` and Conn run `run-1`.
fn handed_off(candidate: Option<Commit>) -> ActiveAgent {
    let mut agent = active(candidate);
    agent.handoffs = vec!["h-1".into()];
    agent
}

/// `agent`'s accepted run ends and its work settles with `receipts`.
fn settle(agent: &mut ActiveAgent, receipts: &[(&str, ReceiptFile)]) -> Transition {
    static SETTLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let Turn::Accepted { run_id, .. } = &agent.turn else {
        panic!("expected an accepted turn")
    };
    let run = run_id.clone();
    let result = format!(
        "{run}:settle-{}",
        SETTLES.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    agent.observe(
        &finished(&run),
        ObserveMode::Automated,
        &[],
        Contract::default(),
    );
    let (settle, files) = settled(&result, receipts);
    agent.observe(&settle, ObserveMode::Automated, &files, Contract::default())
}

/// Only a receipt under a handoff ID Orbit printed in the prompt counts; one named after the Conn run does not.
#[test]
fn only_a_receipt_under_the_handoff_id_hands_off() {
    let mut other = delivery();
    other["candidate_commit"] = json!(OTHER);
    let transition = settle(
        &mut handed_off(None),
        &[("run-1", present(&other)), ("h-1", present(&delivery()))],
    );
    assert!(
        matches!(&transition, Transition::Deliver(id, receipt) if id == "h-1" && receipt.candidate_commit.as_str() == HEAD),
        "{transition:?}"
    );
}

/// The nudge is a new dispatch with its own handoff ID. A receipt under it, or under the step's earlier handoff IDs,
/// hands off, the newest first.
#[test]
fn after_a_nudge_the_newest_handoff_receipt_hands_off_first() {
    let mut implementer = handed_off(None);
    assert!(matches!(
        settle(&mut implementer, &[("h-1", ReceiptFile::Missing)]),
        Transition::Nudge(reason) if reason == "no receipt was written under handoff ID h-1"
    ));
    implementer.queue_prompt("write the receipt".into());
    dispatch_with_handoff(&mut implementer, "h-2", "run-2");
    let mut older = delivery();
    older["candidate_commit"] = json!(OTHER);
    let transition = settle(
        &mut implementer,
        &[("h-1", present(&older)), ("h-2", present(&delivery()))],
    );
    assert!(
        matches!(&transition, Transition::Deliver(id, receipt) if id == "h-2" && receipt.candidate_commit.as_str() == HEAD),
        "{transition:?}"
    );

    let mut late = handed_off(None);
    settle(&mut late, &[]);
    late.queue_prompt("write the receipt".into());
    dispatch_with_handoff(&mut late, "h-2", "run-2");
    assert!(matches!(
        settle(&mut late, &[("h-1", present(&delivery()))]),
        Transition::Deliver(id, _) if id == "h-1"
    ));
}

/// The nudge and the `missing_receipt` attention say why the receipt could not be used, with its ID.
#[test]
fn an_unusable_receipt_is_diagnosed_in_the_nudge_and_the_attention() {
    let nudge = |file: ReceiptFile| match settle(&mut handed_off(None), &[("h-1", file)]) {
        Transition::Nudge(reason) => reason,
        other => panic!("expected a nudge, got {other:?}"),
    };
    let broken = nudge(ReceiptFile::Present("{broken".into()));
    assert!(
        broken.starts_with("receipt h-1: invalid JSON: "),
        "{broken}"
    );

    let mut incomplete = delivery();
    incomplete
        .as_object_mut()
        .unwrap()
        .remove("verification_summary");
    let missing = nudge(present(&incomplete));
    assert!(
        missing.starts_with("receipt h-1: invalid receipt: missing field `verification_summary`"),
        "{missing}"
    );
    let mut blank = delivery();
    blank["verification_summary"] = json!("  ");
    assert!(nudge(present(&blank)).contains("expected nonblank text"));

    let oversized = ReceiptFile::Present(format!(
        "{{\"verification_summary\": \"{}\"}}",
        "x".repeat(130 * 1024)
    ));
    assert_eq!(
        nudge(oversized),
        "receipt h-1: the receipt file is larger than 128 KiB"
    );
    assert!(nudge(ReceiptFile::Invalid).contains("larger than 128 KiB or not UTF-8 text"));
    assert_eq!(
        nudge(ReceiptFile::Unreadable),
        "receipt h-1: the receipt file could not be read"
    );

    // The diagnosis is one bounded line, also for a long serde error.
    let mut long = changes_requested();
    long["blocking_findings"][0]["category"] = json!(format!("\n{}", "y".repeat(4096)));
    let mut reviewer = handed_off(Commit::parse(HEAD));
    let Transition::Nudge(reason) = settle(&mut reviewer, &[("h-1", present(&long))]) else {
        panic!("expected a nudge")
    };
    assert!(reason.len() <= receipt::MAX_DEFECTS, "{}", reason.len());
    assert!(!reason.chars().any(char::is_control), "{reason}");

    // After the nudge, the same diagnosis goes to `missing_receipt`.
    reviewer.queue_prompt("write the receipt".into());
    dispatch_with_handoff(&mut reviewer, "h-2", "run-2");
    let transition = settle(&mut reviewer, &[("h-2", present(&json!([])))]);
    assert!(
        matches!(&transition, Transition::MissingReceipt(reason) if reason.starts_with("receipt h-2: invalid receipt: ")),
        "{transition:?}"
    );
}

/// A review of another commit says which commit it reviewed and which one it must name.
#[test]
fn a_review_of_the_wrong_commit_names_both_commits() {
    let mut reviewer = handed_off(Commit::parse(HEAD));
    let transition = settle(&mut reviewer, &[("h-1", present(&approved(OTHER)))]);
    let Transition::Nudge(reason) = transition else {
        panic!("expected a nudge, got {transition:?}")
    };
    assert_eq!(
        reason,
        format!("receipt h-1: it reviews commit {OTHER}, but the review must name commit {HEAD}")
    );
    // A present but unusable receipt is diagnosed before a missing one, whatever their order.
    let mut later = handed_off(Commit::parse(HEAD));
    later.queue_prompt("n".into());
    dispatch_with_handoff(&mut later, "h-2", "run-2");
    later.nudged = false;
    let Transition::Nudge(reason) = settle(
        &mut later,
        &[
            ("h-2", ReceiptFile::Missing),
            ("h-1", present(&approved(OTHER))),
        ],
    ) else {
        panic!("expected a nudge")
    };
    assert!(
        reason.starts_with("receipt h-1: it reviews commit"),
        "{reason}"
    );
}

/// An interactive turn may end without a receipt; an unusable one counts as none and a valid one hands off.
#[test]
fn an_interactive_turn_ends_with_an_absent_or_unusable_receipt() {
    let end_interactive = |receipts: &[(&str, ReceiptFile)]| {
        let mut agent = handed_off(None);
        agent.observe(
            &finished("run-1"),
            ObserveMode::InteractiveEditing,
            &[],
            Contract::default(),
        );
        let (settle, files) = settled("run-1", receipts);
        agent.observe(
            &settle,
            ObserveMode::InteractiveEditing,
            &files,
            Contract::default(),
        )
    };
    assert!(matches!(
        end_interactive(&[]),
        Transition::InteractiveEnded(None)
    ));
    assert!(matches!(
        end_interactive(&[("h-1", ReceiptFile::Present("{broken".into()))]),
        Transition::InteractiveEnded(None)
    ));
    assert!(matches!(
        end_interactive(&[("h-1", present(&delivery()))]),
        Transition::InteractiveEnded(Some((id, _))) if id == "h-1"
    ));
}

/// Every prompt names its handoff ID and the exact command; the ID is the dispatch's Conn request ID.
#[test]
fn the_handoff_instruction_names_the_id_and_the_command() {
    let id = Uuid::now_v7();
    let text = receipt::handoff(id);
    assert!(
        text.contains(&format!("Receipt handoff ID: {id}")),
        "{text}"
    );
    assert!(
        text.contains(&format!("\n~/.orbit/orbit-receipt {id} <<'EOF'\n")),
        "{text}"
    );
    assert!(!text.contains("conn_thread_read"), "{text}");
    // Time-ordered: a later dispatch's ID sorts after an earlier one, as the node reads the newest first.
    assert!(Uuid::now_v7().to_string() > id.to_string());
}

/// Two requests open on the accepted run resolve on their own, in any order. A request with a missing, blank or
/// stale run matches no run and opens no wait, and Conn Server's replay of an open request after a reconnect changes
/// nothing.
#[test]
fn requests_need_their_own_run_and_resolve_independently() {
    let mut agent = active(None);
    let input = |request: &str, run: Option<&str>| Event::Input {
        request_id: request.into(),
        run_id: run.map(Into::into),
    };
    for run in [None, Some(""), Some("   "), Some("stale-run")] {
        assert!(
            matches!(
                agent.observe(
                    &input("unmatched", run),
                    ObserveMode::Automated,
                    &[],
                    Contract::default()
                ),
                Transition::Ignore
            ),
            "{run:?}"
        );
        assert!(matches!(
            agent.observe(
                &Event::Approval {
                    request_id: "unmatched-approval".into(),
                    run_id: run.map(Into::into),
                },
                ObserveMode::Automated,
                &[],
                Contract::default()
            ),
            Transition::Ignore
        ));
    }
    assert!(matches!(
        agent.observe(
            &input("first", Some("run-1")),
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::AgentQuestion)
    ));
    assert!(matches!(
        agent.observe(
            &Event::Approval {
                request_id: "second".into(),
                run_id: Some("run-1".into()),
            },
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::Approval)
    ));
    // Reconnect replay of both open requests.
    for request in ["first", "second"] {
        assert!(matches!(
            agent.observe(
                &input(request, Some("run-1")),
                ObserveMode::Automated,
                &[],
                Contract::default()
            ),
            Transition::Ignore
        ));
    }
    // The unmatched request was never opened, so its clear changes nothing.
    assert!(matches!(
        agent.observe(
            &Event::Cleared {
                request_id: "unmatched".into()
            },
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Ignore
    ));
    // Resolving the first leaves the second's approval.
    assert!(matches!(
        agent.observe(
            &Event::Cleared {
                request_id: "first".into()
            },
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Attention(AttentionReason::Approval)
    ));
    assert!(matches!(
        agent.observe(
            &Event::Cleared {
                request_id: "second".into()
            },
            ObserveMode::Automated,
            &[],
            Contract::default()
        ),
        Transition::Resume
    ));
}

/// A buffered request without a run opens no wait, as on an accepted turn; one with a run still does.
#[test]
fn a_buffered_request_without_a_run_is_not_awaiting_input() {
    let buffered = |event_id: &str, run: Option<&str>| {
        BufferedObservation::from_observation(&observation(
            "thread",
            event_id,
            Event::Input {
                request_id: event_id.into(),
                run_id: run.map(Into::into),
            },
        ))
    };
    let unmatched = [
        buffered("missing", None),
        buffered("blank", Some(" ")),
        BufferedObservation::from_observation(&observation(
            "thread",
            "settled",
            Event::WorkSettled {
                run_id: "run-1".into(),
            },
        )),
    ];
    assert!(check_buffered_activity(&unmatched).is_ok());
    let open = [buffered("open", Some("run-1"))];
    assert_eq!(
        check_buffered_activity(&open).unwrap_err().code,
        "tasks.awaiting_input"
    );
}

/// Agent A's finished turn keeps sibling B's question and its plain-language reason, on B and on the task. Once B
/// moves on, the task's attention clears.
#[laravel::test(app = app)]
async fn sibling_attention_survives_peer_finish(_app: Application) {
    project().await;
    let group = running_group().await;
    let initial = queue(&group, Role::Implementer, None, "Implement first.")
        .await
        .unwrap();
    store::save(group.id, &initial).await.unwrap();
    let implementer = accept(
        group.id,
        "delivery-1",
        Role::Implementer,
        "Implement first.",
    )
    .await;
    // Sibling B waits for an answer.
    let sibling = store::agent_for(group.id, Role::Reviewer).await.unwrap();
    tasks::transaction(async {
        attention(group.id, sibling, AttentionReason::AgentQuestion).await
    })
    .await
    .unwrap();
    let question = "An agent has a question in Conn.";

    // A asks and answers its own question: B's question stays.
    let ask = observation(
        &implementer.1,
        "ask-delivery-1",
        Event::Input {
            request_id: "a-question".into(),
            run_id: Some("delivery-1".into()),
        },
    );
    assert!(apply(group.id, &ask).await);
    let answered = observation(
        &implementer.1,
        "answered-delivery-1",
        Event::Cleared {
            request_id: "a-question".into(),
        },
    );
    assert!(apply(group.id, &answered).await);
    let attention_now = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(attention_now.reason, AttentionReason::AgentQuestion);
    assert_eq!(attention_now.message.as_deref(), Some(question));

    // A finishes its turn.
    observe_receipt(
        group.id,
        &implementer,
        "delivery-1",
        &checked_delivery_receipt(),
    )
    .await;
    assert_eq!(store::agent(implementer.0).await.unwrap().state, "done");
    let attention_now = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(attention_now.reason, AttentionReason::AgentQuestion);
    assert_eq!(attention_now.message.as_deref(), Some(question));

    let views: Vec<Value> = store::agents(group.id, None)
        .await
        .unwrap()
        .iter()
        .map(|agent| agent.view(group.id))
        .collect();
    let view = |id: i64| views.iter().find(|v| v["id"] == id).unwrap().clone();
    assert_eq!(view(implementer.0)["attention_reason"], Value::Null);
    assert_eq!(view(implementer.0)["attention_message"], Value::Null);
    assert_eq!(view(sibling)["state"], "asking_for_input");
    assert_eq!(view(sibling)["attention_reason"], "agent_question");
    assert_eq!(view(sibling)["attention_message"], question);

    // A failed sibling keeps the details Conn supplied when attention is recomputed.
    tasks::transaction(async {
        flag_agent(
            group.id,
            sibling,
            AgentState::Failed,
            AttentionReason::TurnFailed,
            &conn_failure(&TurnFailure::from_conn(None, None, Some("overloaded"))),
        )
        .await
    })
    .await
    .unwrap();
    tasks::transaction(async { recompute_attention(group.id).await })
        .await
        .unwrap();
    let attention_now = tasks::find(group.id).await.unwrap().attention.unwrap();
    assert_eq!(attention_now.reason, AttentionReason::TurnFailed);
    assert_eq!(
        attention_now.message.as_deref(),
        Some("The agent turn failed in Conn (overloaded).")
    );

    // Another reason hides the sibling's failure for a while. The flag that shows it again has the cause it had before.
    tasks::transaction(async {
        turn_failures::flagged(
            group.id,
            Some(sibling),
            &TurnFailure::from_conn(Some(TurnFailureReason::Fatal), None, Some("overloaded")),
            Utc::now(),
        )
        .await?;
        attention(group.id, implementer.0, AttentionReason::AgentQuestion).await?;
        store::state(implementer.0, AgentState::Done).await?;
        recompute_attention(group.id).await
    })
    .await
    .unwrap();
    turn_failures::assert_causes(
        group.id,
        &[("fatal", Some("overloaded")), ("fatal", Some("overloaded"))],
    )
    .await;

    // B moves on: nothing holds the task's attention.
    tasks::transaction(async {
        store::state(sibling, AgentState::Working).await?;
        recompute_attention(group.id).await
    })
    .await
    .unwrap();
    assert!(tasks::find(group.id).await.unwrap().attention.is_none());
    assert_eq!(
        store::agent(sibling).await.unwrap().view(group.id)["attention_reason"],
        Value::Null
    );
}

#[laravel::test(app = app)]
async fn hub_task_models_precedence_and_frozen_turns(_app: Application) {
    use crate::roles;
    project().await;
    let id = running_task("Hub inheritance").await;
    let agent = store::agent_for(id, Role::Implementer).await.unwrap();
    let first = Uuid::new_v4();
    let frozen = freeze(id, agent, first).await;
    assert_eq!(
        roles::required_models(&wake_tests::Fake::default(), id, 1)
            .await
            .unwrap(),
        ["claude-opus-5-5"]
    );
    roles::set_hub(&json!({"implementer":{"provider_instance_id":"codex","model":"gpt-hub"}}))
        .await
        .unwrap();
    assert_eq!(freeze(id, agent, first).await, frozen);
    assert_eq!(
        roles::required_models(&wake_tests::Fake::default(), id, 1)
            .await
            .unwrap(),
        ["gpt-hub", "claude-opus-5-5"]
    );
    assert_eq!(
        roles::effective(id, 1, Role::Implementer).await.unwrap().1,
        roles::Source::Default
    );
    for model in ["gpt-hub", "gpt-project", "gpt-task"] {
        let choice = json!({"provider_instance_id":"codex","model":model});
        match model {
            "gpt-project" => roles::set_project(1, &json!({"implementer":choice}))
                .await
                .unwrap(),
            "gpt-task" => {
                let mut input = choice;
                input["expected_revision"] = json!(0);
                set_role(id, Role::Implementer, input).await;
            }
            _ => {}
        }
        assert_eq!(
            roles::required_models(&wake_tests::Fake::default(), id, 1)
                .await
                .unwrap(),
            [model, "claude-opus-5-5"]
        );
        assert_eq!(
            freeze(id, agent, Uuid::new_v4()).await,
            TaskTurnTarget::New {
                title: "Implementer agent · Fix checkout".into(),
                model: turn_model("codex", model, None),
            }
        );
    }
}

#[laravel::test(app = wake_tests::app)]
async fn task_family_inheritance_binds_both_roles_and_keeps_agy_effort(_app: Application) {
    use crate::roles;
    project().await;
    let id = running_task("Families").await;
    let fake = wake_tests::fake("awake").await;
    roles::set_hub(&json!({
        "implementer":{"provider_instance_id":"codex","model":"astra"},
        "reviewer":{"provider_instance_id":"claudeAgent","model":"opus","effort":"high"}
    }))
    .await
    .unwrap();
    let neon = json!({"provider_instance_id":"antigravity","model":"neon","effort":"high"});
    roles::set_project(1, &json!({"implementer":neon,"reviewer":neon}))
        .await
        .unwrap();
    roles::set_project(1, &json!({"reviewer":null}))
        .await
        .unwrap();
    let project = roles::project_view(1).await.unwrap();
    assert_eq!(project["reviewer"]["source"], "default");
    assert_eq!(project["reviewer"]["model"], "opus");
    assert_eq!(project["implementer"]["source"], "project");
    assert_eq!(project["implementer"]["model"], "neon");
    assert!(
        roles::required_models(&*fake, id, 1)
            .await
            .unwrap_err()
            .message
            .contains("catalog")
    );
    wake_tests::catalog("list").await;
    let required = roles::required_models(&*fake, id, 1).await.unwrap();
    assert_eq!(required, ["gemini-4-neon", "claude-opus-5-5"]);
    for (role, expected) in [
        (
            Role::Implementer,
            turn_model("antigravity", &required[0], Some("high")),
        ),
        (
            Role::Reviewer,
            turn_model("claudeAgent", &required[1], Some("high")),
        ),
    ] {
        let agent_id = store::agent_for(id, role).await.unwrap();
        let agent = store::agent(agent_id).await.unwrap();
        let frozen = roles::freeze(&*fake, id, 1, &agent, "Fix".into(), Uuid::new_v4())
            .await
            .unwrap();
        assert_eq!(frozen.selection.turn_model(), expected);
        assert!(matches!(frozen.target, TaskTurnTarget::New { model, .. } if model == expected));
        assert_eq!(
            store::agent(agent_id).await.unwrap().launch_selection(),
            frozen.selection
        );
        assert_eq!(
            roles::turns(agent_id).await.unwrap()[0]["model"],
            expected.model
        );
    }
    roles::set_project(1, &Value::Null).await.unwrap();
    let saved = set_role(
        id,
        Role::Reviewer,
        json!({"provider_instance_id":"grok","model":"grok","expected_revision":0}),
    )
    .await;
    assert_eq!(saved["source"], "task");
    assert_eq!(saved["model"], "grok");
    assert_eq!(
        roles::required_models(&*fake, id, 1).await.unwrap(),
        ["gpt-6.10-astra", "grok-4.7"]
    );
}

#[laravel::test(app = app)]
async fn task_objective_integrated_delivery_and_independent_review(_app: Application) {
    tasks_store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')").unwrap().statement().await.unwrap();
    let mut group = insert_task(None).await;
    assert!(group.objectives.is_none());
    group.objectives = Some(serde_json::from_value(json!([
        {"id":"second","position":2,"title":"Test queries","verify_command":"cargo test queries","directory":"api"},
        {"id":"first","position":1,"title":"Empty search","area":"Hub","verify_note":"Inspect empty results"}
    ])).unwrap());
    tasks_store::save(&group, Utc::now()).await.unwrap();
    let task = group.id;
    let version = crate::brief_review::record(task, Utc::now()).await.unwrap();
    queue_first_turn(task, None).await.unwrap();
    let Step::Agent(ActiveAgent {
        turn: Turn::Pending {
            prompt: Some(prompt),
            ..
        },
        ..
    }) = store::workflow(task).await.unwrap().unwrap().step
    else {
        panic!("missing objective prompt")
    };
    assert!(prompt.find("Empty search").unwrap() < prompt.find("Test queries").unwrap());
    assert!(prompt.contains("Inspect empty results"));
    assert!(prompt.contains("Do not run full test suites."));
    for absent in [
        "cargo test queries",
        "verify_command",
        "directory",
        "Orbit runs",
    ] {
        assert!(!prompt.contains(absent), "{absent}");
    }
    let implementer = accept(task, "delivery", Role::Implementer, "objective_evidence").await;
    let reports = json!([{"id":"second","evidence":"Added query coverage"},{"id":"first","evidence":"Rendered empty results"}]);
    let delivered = json!({
        "candidate_commit": HEAD,
        "verification_summary": "Inspected the empty query path.",
        "objective_evidence": reports,
    });
    observe_receipt(task, &implementer, "delivery", &delivered).await;
    let saved = tasks::find(task).await.unwrap();
    assert_eq!(
        crate::brief_review::record(task, Utc::now()).await.unwrap(),
        version
    );
    assert!(
        saved
            .objectives
            .as_ref()
            .unwrap()
            .iter()
            .all(|item| item.checked)
    );
    assert!(tasks_store::subtasks(task).await.unwrap().is_empty());
    let evidence = crate::evidence::of(task, None).await.unwrap();
    assert_eq!(evidence["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(evidence["deliveries"][0]["objective_evidence"], reports);
    assert_eq!(evidence["deliveries"][0]["reported_checks"], json!([]));
    assert_eq!(evidence["checks"], json!([]));
    assert_eq!(evidence["reviews"], json!([]));
    Box::pin(check(task)).await;
    let reviewer = accept(
        task,
        "review",
        Role::Reviewer,
        "Independently assess each criterion",
    )
    .await;
    assert_ne!(reviewer.0, implementer.0);
    let mut approval = approved(HEAD);
    approval["objective_evidence"] = json!([{"id":"first","evidence":"Checked empty results in diff"},{"id":"second","evidence":"Inspected query coverage"}]);
    observe_receipt(task, &reviewer, "review", &approval).await;
    let evidence = crate::evidence::of(task, None).await.unwrap();
    assert_eq!(
        evidence["reviews"][0]["objective_evidence"],
        approval["objective_evidence"]
    );
    assert_eq!(evidence["reviews"][0]["commit"], HEAD);
    assert_eq!(store::agents(task, None).await.unwrap().len(), 2);
    feedback::append(saved.id, "correction:1", "Keep filters")
        .await
        .unwrap();
    assert!(feedback::pending(task).await.unwrap());
    assert!(tasks_store::subtasks(task).await.unwrap().is_empty());
}

#[test]
fn task_objective_receipts_require_exact_ids_and_pinned_approval() {
    let items: Vec<TaskObjective> = serde_json::from_value(json!([
        {"id":"a","position":1,"title":"A","verify_note":"inspect"},
        {"id":"b","position":2,"title":"B","verify_command":"test"}
    ]))
    .unwrap();
    let candidate = Commit::parse(HEAD).unwrap();
    let contract = Contract {
        objectives: &items,
        ..Contract::default()
    };
    let a = json!({"id":"a","evidence":"inspected"});
    let b = json!({"id":"b","evidence":"passed"});
    let mode = ObserveMode::Automated;
    for (mut receipt, expected) in [(delivery(), None), (approved(HEAD), Some(&candidate))] {
        assert!(decide(expected, mode, "run", &present(&receipt), contract).is_err());
        assert!(
            decide(
                expected,
                mode,
                "run",
                &present(&receipt),
                Contract::default()
            )
            .is_ok()
        );
        for invalid in [
            json!([a]),
            json!([a, a]),
            json!([a,{"id":"foreign","evidence":"text"}]),
            json!([a,{"id":"b","evidence":" "}]),
        ] {
            receipt["objective_evidence"] = invalid;
            assert!(decide(expected, mode, "run", &present(&receipt), contract).is_err());
        }
    }
    let mut stale = approved(OTHER);
    stale["objective_evidence"] = json!([a, b]);
    assert!(decide(Some(&candidate), mode, "run", &present(&stale), contract).is_err());
    let mut changes = changes_requested();
    changes["objective_evidence"] = json!([a]);
    let blocked = json!({"commit":HEAD,"verdict":"blocked","capability":"network","reason":"offline","required_evidence":["live check"]});
    assert!(decide(Some(&candidate), mode, "run", &present(&changes), contract).is_ok());
    assert!(decide(Some(&candidate), mode, "run", &present(&blocked), contract).is_err());
}
