//! A Conn run that failed: Orbit continues it only when Conn itself confirms a passing failure of the task's current run.
//!
//! The run's failure event and its state read by run ID lead to the same decision ([`judge`], [`super::reconcile_active_turn`]).
//! A passing failure is first only observed: the turn stays the active one until Conn answers that exactly this run
//! failed for that reason, that it is still the thread's newest run and that no work of the thread goes on. Then the turn
//! ends and its retry is scheduled ([`end_run`]), or the streak is spent and the task stops. When the retry is due
//! ([`retry_failed_turn`]), Conn is asked again. Anything else than the same answer makes the turn active again, so the
//! watchdog settles, waits or stops as for any other turn, and no second run ever starts beside another.

use super::{
    ActiveAgent, ActiveTurnCoords, Agent, AgentState, Arc, AttentionReason, DateTime, Host,
    HostResult, SLUG, Step, TaskTurnStatus, ThreadActivity, TimeDelta, Turn, Utc, Workflow,
    changed, conn_failure, dispatch_with_host, flag_agent, recompute_attention, store, tasks,
    tasks_store, wake,
};
use crate::{
    retries::{self, EXHAUSTED, Retry, RetryKind},
    turn_failures::{self, FailedRun, TurnFailure},
};
use orbit_proto::conn::TurnFailureReason;

/// How long after a run failed Orbit keeps asking Conn to confirm it before a person must look.
const CONFIRM_LIMIT: TimeDelta = TimeDelta::minutes(15);

/// What the agent is asked after its run failed. It repeats no work, and no reminder about a receipt: the conversation
/// holds both.
const CONTINUE_PROMPT: &str = "Your previous run in this conversation stopped early because the model provider or the connection to it failed for a moment. Continue the same work from where it stopped. Look at the current state first, and do not repeat a step that already finished.";

pub(super) const UNCONFIRMED: &str =
    "Conn did not confirm how the run ended, so Orbit did not continue it.";
const CONTRADICTED: &str = "Conn's reports about the run disagree, so Orbit did not continue it.";
const SUPERSEDED: &str =
    "Another run followed it in the conversation, so Orbit did not continue it.";
const NOT_RESUMABLE: &str = "Orbit cannot safely continue this conversation by itself.";

/// What Conn's answer says about a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Judged {
    /// A run or other work of the thread still goes on.
    Busy,
    /// Not enough evidence to decide.
    Unproven,
    /// The run completed and the thread's work is settled.
    Completed,
    /// Exactly this run failed, it is the newest one and the thread's work is settled.
    Failed(TurnFailure),
    /// It failed, or was said to, but a retry could repeat or compete with other work.
    Unsafe(TurnFailure, &'static str),
}

/// Judges run `run` from Conn's `activity`, with the failure an event already reported for it, if any.
pub(super) fn judge(
    run: &str,
    observed: Option<&TurnFailure>,
    activity: Option<&ThreadActivity>,
) -> Judged {
    let Some(activity) = activity else {
        return Judged::Unproven;
    };
    if activity.busy() {
        return Judged::Busy;
    }
    let Some(state) = activity.run.as_ref().filter(|state| state.run_id == run) else {
        return Judged::Unproven;
    };
    if activity.work_settled != Some(true) {
        return Judged::Unproven;
    }
    let unknown = |failure: &TurnFailure| TurnFailure {
        reason: TurnFailureReason::Unknown,
        ..failure.clone()
    };
    match (state.status.as_str(), observed) {
        ("completed", _) => Judged::Completed,
        ("failed", _) => {
            let told = TurnFailure::of_run(state);
            if observed.is_some_and(|observed| observed.reason != told.reason) {
                return Judged::Unsafe(unknown(&told), CONTRADICTED);
            }
            match activity.latest_run_id.as_deref() {
                Some(latest) if latest == run => Judged::Failed(told),
                Some(_) => Judged::Unsafe(told, SUPERSEDED),
                None => Judged::Unproven,
            }
        }
        // Interrupted or cancelled, although an event said it failed.
        (_, Some(observed)) => Judged::Unsafe(unknown(observed), CONTRADICTED),
        (_, None) => Judged::Unproven,
    }
}

/// Whether `failed_at` is long enough ago that a missing confirmation stops the task.
pub(super) fn confirmation_expired(failed_at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(failed_at) >= CONFIRM_LIMIT
}

/// Whether the saved turn can go on in its own conversation: a caller's own turn is never sent for them, and an agent
/// without its conversation would start over.
fn resumable(workflow: &Workflow, agent: &Agent) -> bool {
    !workflow.is_interactive_editing()
        && !workflow.review.held
        && agent.conversation_id.is_some()
        && agent.unrestricted_review().is_none()
}

/// Ends the task's active turn after its run failed, under the task lock: schedules its retry, or flags `turn_failed`.
/// `obstacle` says why a retry would be unsafe. Answers whether the task stopped.
pub(super) async fn end_run(
    task: i64,
    failure: &TurnFailure,
    obstacle: Option<&'static str>,
    failed_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> HostResult<bool> {
    tasks::transaction(async {
        let Some(mut workflow) = store::workflow(task).await? else {
            return Ok(false);
        };
        let Step::Agent(active) = &mut workflow.step else {
            return Ok(false);
        };
        let agent_id = active.id;
        let Turn::Accepted {
            run_id, terminal, ..
        } = &mut active.turn
        else {
            return Ok(false);
        };
        *terminal = true;
        let run_id = run_id.clone();
        let of = FailedRun {
            task,
            agent: agent_id,
            run: &run_id,
        };
        store::save(task, &workflow).await?;
        let message = conn_failure(failure);
        let transient = failure.reason.transient();
        let obstacle = obstacle.or((transient
            && !resumable(&workflow, &store::agent(agent_id).await?))
        .then_some(NOT_RESUMABLE));
        if transient
            && obstacle.is_none()
            && let Some(retries) =
                retries::schedule_failed_turn(task, &run_id, &message, now).await?
        {
            tracing::info!(
                task,
                run_id,
                reason = failure.reason.as_str(),
                retries,
                "A task agent run failed for a passing cause; its retry waits"
            );
            turn_failures::retried(of, failure, retries, failed_at).await?;
            store::state(agent_id, AgentState::Working).await?;
            recompute_attention(task).await?;
            changed(task).await?;
            return Ok(false);
        }
        let message = match obstacle {
            Some(obstacle) => format!("{message} {obstacle} Use task:start to retry."),
            None if transient => format!("{message} {EXHAUSTED} Use task:start to retry."),
            None => message,
        };
        stop_run(of, failure, &message, failed_at).await?;
        changed(task).await?;
        Ok(true)
    })
    .await
}

/// Flags `turn_failed` for a run that failed for good, in the caller's transaction. Nothing sends the turn again but a
/// person: neither its own retry nor the watchdog's.
pub(super) async fn stop_run(
    of: FailedRun<'_>,
    failure: &TurnFailure,
    message: &str,
    failed_at: DateTime<Utc>,
) -> HostResult<()> {
    retries::unschedule_failed_turn(of.task).await?;
    retries::done(of.task, RetryKind::StalledTurn).await?;
    flag_agent(
        of.task,
        of.agent,
        AgentState::Failed,
        AttentionReason::TurnFailed,
        message,
    )
    .await?;
    let retries = retries::failed_turns(of.task).await?;
    turn_failures::stopped(of, failure, retries, failed_at).await
}

/// A turn of `task` ended well, in the caller's transaction: the streak of failed turns ends here and nowhere else.
pub(super) async fn turn_succeeded(task: i64) -> HostResult<()> {
    retries::done(task, RetryKind::TurnFailure).await?;
    turn_failures::recovered(task, Utc::now()).await
}

/// The saved turn whose failed run `run` waits to be continued.
fn waiting_turn<'a>(workflow: &'a Workflow, run: &str) -> Option<&'a ActiveAgent> {
    let Step::Agent(active) = &workflow.step else {
        return None;
    };
    matches!(&active.turn, Turn::Accepted { run_id, terminal: true, .. } if run_id == run)
        .then_some(active)
}

/// Whether `task`'s scheduled retry still names the failed run its saved turn ended with.
pub(crate) async fn failed_turn_matches(task: i64) -> HostResult<bool> {
    let Some(run) = retries::get(task, RetryKind::TurnFailure)
        .await?
        .and_then(|retry| retry.run)
    else {
        return Ok(false);
    };
    Ok(store::workflow(task)
        .await?
        .is_some_and(|workflow| waiting_turn(&workflow, &run).is_some()))
}

/// Runs a due retry of a failed run: asks Conn about the run again without the task lock, then, under it, claims the
/// retry and saves the prompt in one transaction, and sends it to the same conversation. An answer that is not the same
/// failure makes the turn active again and the watchdog decides it.
pub(crate) async fn retry_failed_turn(
    host: &Arc<dyn Host>,
    retry: &Retry,
    now: DateTime<Utc>,
) -> HostResult<()> {
    let task = retry.task;
    let Some(run) = retry.run.as_deref() else {
        return Ok(());
    };
    let Some(coords) = waiting_coords(task, run).await? else {
        return Ok(());
    };
    let Some((failure, failed_at)) = turn_failures::undecided(task, run).await? else {
        return Ok(());
    };
    let judged = match (coords.instance_id, &coords.conn_ref) {
        (Some(instance), Some((environment, thread))) => match host
            .task_turn_status(instance, environment, thread, run)
            .await?
        {
            TaskTurnStatus::Active { activity, .. } => {
                judge(run, Some(&failure), activity.as_deref())
            }
            TaskTurnStatus::Failed { .. } => Judged::Unsafe(
                TurnFailure::only(TurnFailureReason::InstanceUnavailable),
                NOT_RESUMABLE,
            ),
            _ => Judged::Unproven,
        },
        _ => Judged::Unsafe(failure.clone(), NOT_RESUMABLE),
    };

    let lock = match host.try_lock(SLUG, &task.to_string()) {
        Ok(lock) => lock,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    // Only the retry and the turn that were read: another tick, a start or a cancel can have come between.
    let group = tasks::find(task).await?;
    if retries::get(task, RetryKind::TurnFailure).await?.as_ref() != Some(retry)
        || group.attention.is_some()
        || !tasks::status_of(&group)?.active()
        || !failed_turn_matches(task).await?
    {
        return Ok(());
    }
    match judged {
        Judged::Failed(_) => {}
        Judged::Unproven if !confirmation_expired(failed_at, now) => {
            return tasks::transaction(retries::postpone(task, RetryKind::TurnFailure, now)).await;
        }
        Judged::Unproven => {
            end_run(task, &failure, Some(UNCONFIRMED), failed_at, now).await?;
            drop(lock);
            crate::park::schedule(task).await;
            return Ok(());
        }
        Judged::Unsafe(failure, obstacle) if obstacle != SUPERSEDED => {
            end_run(task, &failure, Some(obstacle), failed_at, now).await?;
            drop(lock);
            crate::park::schedule(task).await;
            return Ok(());
        }
        // The thread went on, or the run ended well after all: a receipt may be there.
        Judged::Busy | Judged::Completed | Judged::Unsafe(..) => {
            reopen(task, run, now).await?;
            drop(lock);
            if super::reconcile_active_turn(host, task, now).await? {
                crate::park::schedule(task).await;
            }
            return Ok(());
        }
    }

    if !tasks::transaction(resume(task, retry, now)).await? {
        return Ok(());
    }
    tracing::info!(
        task,
        run_id = run,
        attempt = retry.attempts + 1,
        reason = failure.reason.as_str(),
        "Continuing a failed task agent run"
    );
    let sent = async {
        if wake::ready(&**host, task).await? {
            dispatch_with_host(host, task).await?;
        }
        HostResult::Ok(())
    }
    .await;
    if let Err(error) = &sent {
        // The prompt is saved with its request ID: the dispatch retry sends the same request, never another run.
        tasks::transaction(retries::record(
            task,
            RetryKind::TurnDispatch,
            &error.message,
            None,
        ))
        .await?;
    }
    sent
}

/// Claims `retry` and queues the prompt that continues the turn, in the caller's transaction. The turn keeps its agent,
/// candidate, reminder and the handoff IDs its earlier prompts named.
async fn resume(task: i64, retry: &Retry, now: DateTime<Utc>) -> HostResult<bool> {
    let Some(mut workflow) = store::workflow(task).await? else {
        return Ok(false);
    };
    let Step::Agent(active) = &mut workflow.step else {
        return Ok(false);
    };
    if !retries::claim(retry, now).await? {
        return Ok(false);
    }
    active.queue_prompt(CONTINUE_PROMPT.to_owned());
    store::state(active.id, AgentState::Working).await?;
    store::save(task, &workflow).await?;
    changed(task).await?;
    Ok(true)
}

/// Makes the turn of failed run `run` active again and takes its retry back. The streak keeps its count.
async fn reopen(task: i64, run: &str, now: DateTime<Utc>) -> HostResult<()> {
    tasks::transaction(async {
        let Some(mut workflow) = store::workflow(task).await? else {
            return Ok(());
        };
        if let Step::Agent(active) = &mut workflow.step
            && let Turn::Accepted {
                terminal,
                last_progress_at,
                ..
            } = &mut active.turn
        {
            *terminal = false;
            *last_progress_at = Some(now);
        }
        store::save(task, &workflow).await?;
        retries::unschedule_failed_turn(task).await?;
        turn_failures::reopen(task, run).await?;
        changed(task).await
    })
    .await
}

/// Where the failed turn that waits for its retry ran.
async fn waiting_coords(task: i64, run: &str) -> HostResult<Option<ActiveTurnCoords>> {
    let Some(workflow) = store::workflow(task).await? else {
        return Ok(None);
    };
    let Some(active) = waiting_turn(&workflow, run) else {
        return Ok(None);
    };
    let agent = store::agent(active.id).await?;
    Ok(Some(ActiveTurnCoords {
        agent_id: active.id,
        run_id: run.to_owned(),
        instance_id: tasks_store::task_instance(task)
            .await?
            .and_then(|binding| binding.instance_id),
        conn_ref: agent.environment_id.zip(agent.conversation_id),
    }))
}
