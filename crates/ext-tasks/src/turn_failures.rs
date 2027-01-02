//! Why agent runs failed (`task_turn_failures`): the typed reason Conn gave, kept per run.
//!
//! The history outlives the attention flag's message, which any later `turn_failed` replaces, and it also holds the runs
//! Orbit retried without a flag. Only the shared reason decides anything ([`TurnFailureReason::transient`]); the class
//! and code are kept for people, and only when they read as plain words.
//!
//! Every `turn_failed` flag has a row that names its cause. One no Conn run raised, as when a prompt never went out, has
//! a row of its own ([`flagged`]) that only the flag counts of `task:insights` read: it is no failed run.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use laravel::db::Row;
use orbit_extension::{HostResult, Refusal};
use orbit_proto::conn::{RunState, TurnFailureReason};
use serde::Serialize;

use crate::store::{self, sql, ts};

/// Starts the `run_id` of a row that names the cause of a flag no Conn run raised. The flag's event ID follows.
pub(crate) const FLAG: &str = "flag:";

/// One run's failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnFailure {
    pub reason: TurnFailureReason,
    pub class: Option<String>,
    pub code: Option<String>,
}

/// `text` when it is one plain word. A provider's code is untrusted.
fn word(text: Option<&str>) -> Option<String> {
    text.and_then(orbit_redact::plain_word)
}

/// The exact tool refusal safe to log, and its subcode (or the tool if no code was given).
/// A plain word must match in full, including any whitespace the redactor would trim.
pub(crate) fn refused_tool(error: &Refusal) -> Option<(&str, &str)> {
    let refusal = error
        .message
        .strip_prefix("conn.prompt_refused: Conn refused ")?;
    let plain = |word: &str| orbit_redact::plain_word(word).as_deref() == Some(word);
    let code = match refusal.split_once(' ') {
        None => refusal,
        Some((tool, code)) if plain(tool) => code.strip_prefix('(')?.strip_suffix(')')?,
        Some(_) => return None,
    };
    plain(code).then_some((refusal, code))
}

impl TurnFailure {
    /// What Conn said about a failed run. A missing reason is unknown.
    pub(crate) fn from_conn(
        reason: Option<TurnFailureReason>,
        class: Option<&str>,
        code: Option<&str>,
    ) -> Self {
        Self {
            reason: reason.unwrap_or_default(),
            class: word(class),
            code: word(code),
        }
    }

    pub(crate) fn of_run(run: &RunState) -> Self {
        Self::from_conn(
            run.error_reason,
            run.error_class.as_deref(),
            run.error_code.as_deref(),
        )
    }

    /// A failure the Hub itself found.
    pub(crate) fn only(reason: TurnFailureReason) -> Self {
        Self {
            reason,
            class: None,
            code: None,
        }
    }

    /// Only known agent envelopes can refine a generic dispatch error. Never keep their free text.
    pub(crate) fn dispatch(error: &Refusal) -> Self {
        let code = match error.code {
            "conn.prompt_failed" if error.message.starts_with("conn.provider_cli_missing:") => {
                "conn.provider_cli_missing"
            }
            "conn.prompt_failed" if error.message.starts_with("conn.instance_unavailable:") => {
                "conn.instance_unavailable"
            }
            "conn.prompt_failed" if error.message.starts_with("conn.environment_asleep:") => {
                "conn.environment_asleep"
            }
            "conn.prompt_failed" if error.message.starts_with("conn.environment_missing:") => {
                "conn.environment_missing"
            }
            "conn.prompt_failed" if error.message.starts_with("tasks.receipt_files_failed:") => {
                "tasks.receipt_files_failed"
            }
            "conn.prompt_failed" => {
                if let Some((_, code)) = refused_tool(error) {
                    return Self {
                        reason: TurnFailureReason::DispatchFailed,
                        class: Some("prompt_refused".into()),
                        code: Some(code.to_owned()),
                    };
                }
                error.code
            }
            code => code,
        };
        let reason = match code {
            "tasks.instance_unavailable"
            | "conn.instance_unavailable"
            | "conn.environment_asleep"
            | "conn.environment_missing" => TurnFailureReason::InstanceUnavailable,
            // A person must restore these. A credential its node has not fetched yet only held the prompt back.
            "ai_router.credential_revoked" | "ai_router.credential_mismatch" => {
                TurnFailureReason::AuthFailed
            }
            _ => TurnFailureReason::DispatchFailed,
        };
        Self {
            reason,
            class: None,
            code: word(code.rsplit('.').next()),
        }
    }
}

/// Where a failed run belongs.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FailedRun<'a> {
    pub task: i64,
    pub agent: i64,
    pub run: &'a str,
}

/// Records a failure Orbit learned of and has not decided yet, after `retries` earlier automatic retries. A repeat
/// changes nothing.
pub(crate) async fn observe(
    of: FailedRun<'_>,
    failure: &TurnFailure,
    retries: u32,
    at: DateTime<Utc>,
) -> HostResult<()> {
    write(of, failure, retries, "observed", at).await
}

/// Records, in the caller's transaction, that a retry of the run waits. None ran yet, and a cancel can still keep it
/// from running.
pub(crate) async fn waiting(
    of: FailedRun<'_>,
    failure: &TurnFailure,
    retries: u32,
    at: DateTime<Utc>,
) -> HostResult<()> {
    write(of, failure, retries, "waiting", at).await
}

/// Records that the run's failure stopped the task, with the `turn_failed` flag raised for it in this transaction.
pub(crate) async fn stopped(
    of: FailedRun<'_>,
    failure: &TurnFailure,
    retries: u32,
    at: DateTime<Utc>,
) -> HostResult<()> {
    write(of, failure, retries, "stopped", at).await?;
    sql("UPDATE task_turn_failures SET attention_event_id =
             (SELECT id FROM task_attention_events
              WHERE task_id = ?1 AND cleared_at IS NULL AND reason = 'turn_failed')
         WHERE task_id = ?1 AND run_id = ?2")?
    .bind(of.task)
    .bind(of.run)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Names, in the caller's transaction, why `task`'s open `turn_failed` flag was raised without a failed Conn run. The
/// first cause of a flag stays: a later message on it never changes its reason. `agent` is the one whose turn it was, or
/// the task's newest agent, or 0 when it has none yet.
pub(crate) async fn flagged(
    task: i64,
    agent: Option<i64>,
    failure: &TurnFailure,
    at: DateTime<Utc>,
) -> HostResult<()> {
    sql("INSERT INTO task_turn_failures
             (task_id, agent_id, run_id, reason, error_class, error_code, outcome, failed_at, attention_event_id)
         SELECT ?1, coalesce(?2, (SELECT max(a.id) FROM task_agents a WHERE a.task_id = ?1), 0),
                ?3 || e.id, ?4, ?5, ?6, 'stopped', ?7, e.id
         FROM task_attention_events e
         WHERE e.task_id = ?1 AND e.cleared_at IS NULL AND e.reason = 'turn_failed'
           AND NOT EXISTS (SELECT 1 FROM task_turn_failures f WHERE f.attention_event_id = e.id)")?
    .bind(task)
    .bind(agent)
    .bind(FLAG)
    .bind(failure.reason.as_str())
    .bind(failure.class.as_deref())
    .bind(failure.code.as_deref())
    .bind(ts(at))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// Gives a `turn_failed` flag that shows again, because `agent` still holds it, the cause it had before.
pub(crate) async fn flagged_again(task: i64, agent: i64) -> HostResult<()> {
    let Some(row) = sql(
        "SELECT reason, error_class, error_code, failed_at FROM task_turn_failures
         WHERE task_id = ?1 AND agent_id = ?2 AND outcome = 'stopped' ORDER BY id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(agent)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(());
    };
    let (failure, at) = stored(&row)?;
    flagged(task, Some(agent), &failure, at).await
}

/// Keeps one row per run. A decision keeps the time the run failed, and an observation never undoes a decision.
async fn write(
    of: FailedRun<'_>,
    failure: &TurnFailure,
    retries: u32,
    outcome: &str,
    at: DateTime<Utc>,
) -> HostResult<()> {
    sql("INSERT INTO task_turn_failures
             (task_id, agent_id, run_id, reason, error_class, error_code, retries, outcome, failed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (task_id, run_id) DO UPDATE SET reason = excluded.reason, error_class = excluded.error_class,
             error_code = excluded.error_code, retries = excluded.retries, outcome = excluded.outcome
         WHERE excluded.outcome <> 'observed'")?
    .bind(of.task)
    .bind(of.agent)
    .bind(of.run)
    .bind(failure.reason.as_str())
    .bind(failure.class.as_deref())
    .bind(failure.code.as_deref())
    .bind(i64::from(retries))
    .bind(outcome)
    .bind(ts(at))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// The run's retry was claimed and its prompt saved, in the caller's transaction.
pub(crate) async fn retried(task: i64, run: &str) -> HostResult<()> {
    sql(
        "UPDATE task_turn_failures SET outcome = 'retried', retries = retries + 1
         WHERE task_id = ?1 AND run_id = ?2 AND outcome = 'waiting'",
    )?
    .bind(task)
    .bind(run)
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// A retry found the thread changed: the failure is undecided again.
pub(crate) async fn reopen(task: i64, run: &str) -> HostResult<()> {
    sql("UPDATE task_turn_failures SET outcome = 'observed' WHERE task_id = ?1 AND run_id = ?2 AND outcome = 'waiting'")?
        .bind(task)
        .bind(run)
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// The failure recorded for run `run` of `task` and when it failed, while nothing was done about it yet.
pub(crate) async fn undecided(
    task: i64,
    run: &str,
) -> HostResult<Option<(TurnFailure, DateTime<Utc>)>> {
    let Some(row) = sql(
        "SELECT reason, error_class, error_code, failed_at FROM task_turn_failures
         WHERE task_id = ?1 AND run_id = ?2 AND outcome IN ('observed', 'waiting')",
    )?
    .bind(task)
    .bind(run)
    .select_one()
    .await
    .map_err(crate::database_error)?
    else {
        return Ok(None);
    };
    stored(&row).map(Some)
}

/// Why run `run` of `task` did not end well, or `None` when it did.
pub(crate) async fn ended_badly(task: i64, run: &str) -> HostResult<Option<TurnFailureReason>> {
    let reason = sql("SELECT reason FROM task_turn_failures
         WHERE task_id = ?1 AND run_id = ?2 AND outcome <> 'settled'")?
    .bind(task)
    .bind(run)
    .scalar::<String>()
    .await
    .map_err(crate::database_error)?;
    Ok(reason.as_deref().map(TurnFailureReason::parse))
}

/// Whether Orbit gave run `run` of `task` up, rather than Conn reporting how it ended: the run can still go on there.
pub(crate) async fn given_up(task: i64, run: &str) -> HostResult<bool> {
    Ok(ended_badly(task, run).await?.is_some_and(|reason| {
        matches!(
            reason,
            TurnFailureReason::Stalled
                | TurnFailureReason::Unconfirmed
                | TurnFailureReason::InstanceUnavailable
        )
    }))
}

/// The failure and its time in a row of `reason, error_class, error_code, failed_at`.
fn stored(row: &Row) -> HostResult<(TurnFailure, DateTime<Utc>)> {
    let failure = || -> laravel::Result<(TurnFailure, String)> {
        Ok((
            TurnFailure {
                reason: TurnFailureReason::parse(&row.try_get::<String>(0)?),
                class: row.try_get(1)?,
                code: row.try_get(2)?,
            },
            row.try_get(3)?,
        ))
    };
    let (failure, at) = failure().map_err(crate::database_error)?;
    Ok((failure, store::parse_time(&at)?))
}

/// A turn of `task` ended well: the failed runs before it recovered, and one still undecided did no harm. The runs that
/// stopped the task keep their flag's own record.
pub(crate) async fn recovered(task: i64, now: DateTime<Utc>) -> HostResult<()> {
    sql("UPDATE task_turn_failures SET recovered_at = ?2,
             outcome = CASE outcome WHEN 'observed' THEN 'settled' ELSE outcome END
         WHERE task_id = ?1 AND recovered_at IS NULL AND outcome <> 'stopped'")?
    .bind(task)
    .bind(ts(now))
    .statement()
    .await
    .map_err(crate::database_error)?;
    Ok(())
}

/// The failed run behind a task's current `turn_failed` flag, as `attention.failure` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Shown {
    pub run_id: String,
    pub reason: String,
    pub error_class: Option<String>,
    pub error_code: Option<String>,
    pub retries: i64,
    pub failed_at: DateTime<Utc>,
}

/// [`Shown`] of each task in the JSON list `ids` that `turn_failed` flags now, from the flag's newest failed run.
pub(crate) async fn shown(ids: &str) -> store::Result<HashMap<i64, Shown>> {
    let rows = sql(
        "SELECT f.task_id, f.run_id, f.reason, f.error_class, f.error_code, f.retries, f.failed_at
         FROM task_turn_failures f JOIN tasks t ON t.id = f.task_id AND t.attention_reason = 'turn_failed'
         WHERE f.task_id IN (SELECT value FROM json_each(?1))
           AND f.attention_event_id = (SELECT max(e.id) FROM task_attention_events e
                                       WHERE e.task_id = f.task_id AND e.reason = 'turn_failed')
           AND f.run_id NOT LIKE ?2 || '%'
         ORDER BY f.id",
    )?
    .bind(ids)
    .bind(FLAG)
    .select()
    .await?;
    let mut shown = HashMap::new();
    for row in rows {
        shown.insert(
            row.try_get(0)?,
            Shown {
                run_id: row.try_get(1)?,
                reason: TurnFailureReason::parse(&row.try_get::<String>(2)?)
                    .as_str()
                    .to_owned(),
                error_class: word(row.try_get::<Option<String>>(3)?.as_deref()),
                error_code: word(row.try_get::<Option<String>>(4)?.as_deref()),
                retries: row.try_get(5)?,
                failed_at: store::parse_time(&row.try_get::<String>(6)?)?,
            },
        );
    }
    Ok(shown)
}

/// The reason and code of each `turn_failed` flag of `task`, oldest first, as `task:insights` counts them. `None` is a
/// flag without a cause, which it counts as `unknown`.
#[cfg(test)]
pub(crate) async fn causes(task: i64) -> Vec<Option<(String, Option<String>)>> {
    let rows = sql(
        "SELECT (SELECT json_array(f.reason, f.error_code) FROM task_turn_failures f
                 WHERE f.attention_event_id = e.id ORDER BY f.id DESC LIMIT 1)
         FROM task_attention_events e WHERE e.task_id = ?1 AND e.reason = 'turn_failed' ORDER BY e.id",
    )
    .unwrap()
    .bind(task)
    .select()
    .await
    .unwrap();
    rows.iter()
        .map(|row| {
            row.try_get::<Option<String>>(0)
                .unwrap()
                .map(|cause| serde_json::from_str(&cause).unwrap())
        })
        .collect()
}

/// Asserts what [`causes`] tells of `task`.
#[cfg(test)]
pub(crate) async fn assert_causes(task: i64, expected: &[(&str, Option<&str>)]) {
    let expected: Vec<_> = expected
        .iter()
        .map(|(reason, code)| Some(((*reason).to_owned(), code.map(str::to_owned))))
        .collect();
    assert_eq!(causes(task).await, expected);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dispatch_refusal_names_its_reason_and_never_its_text() {
        use TurnFailureReason::{AuthFailed, DispatchFailed, InstanceUnavailable};
        for (code, reason, word) in [
            ("conn.prompt_failed", DispatchFailed, "prompt_failed"),
            (
                "ai_router.credential_missing",
                DispatchFailed,
                "credential_missing",
            ),
            (
                "ai_router.credential_revoked",
                AuthFailed,
                "credential_revoked",
            ),
            (
                "ai_router.credential_mismatch",
                AuthFailed,
                "credential_mismatch",
            ),
            (
                "conn.instance_unavailable",
                InstanceUnavailable,
                "instance_unavailable",
            ),
            ("validation_failed", DispatchFailed, "validation_failed"),
        ] {
            let refusal = Refusal::conflict(code, "TOKEN=synthetic-test-value at /srv/private");
            let failure = TurnFailure::dispatch(&refusal);
            assert_eq!(
                (failure.reason, failure.code.as_deref()),
                (reason, Some(word))
            );
            assert_eq!(failure.class, None);
            assert!(!failure.reason.transient(), "{code}");
            assert!(!format!("{failure:?}").contains("synthetic"), "{failure:?}");
        }
    }

    #[test]
    fn dispatch_keeps_only_exact_agent_subcodes() {
        use TurnFailureReason::{DispatchFailed, InstanceUnavailable};
        let dispatch = |message: &str| {
            TurnFailure::dispatch(&Refusal::new(502, "conn.prompt_failed", message))
        };
        for (message, reason, class, code) in [
            (
                "conn.prompt_refused: Conn refused open_folder (folder_owned_by_other_project)",
                DispatchFailed,
                Some("prompt_refused"),
                "folder_owned_by_other_project",
            ),
            (
                "conn.prompt_refused: Conn refused open_folder",
                DispatchFailed,
                Some("prompt_refused"),
                "open_folder",
            ),
            (
                "conn.provider_cli_missing: TOKEN=synthetic-test-value",
                DispatchFailed,
                None,
                "provider_cli_missing",
            ),
            (
                "conn.instance_unavailable: /srv/private",
                InstanceUnavailable,
                None,
                "instance_unavailable",
            ),
            (
                "conn.environment_asleep: instance 7 is asleep TOKEN=synthetic-test-value",
                InstanceUnavailable,
                None,
                "environment_asleep",
            ),
            (
                "conn.environment_missing: instance 7 has no container /srv/private",
                InstanceUnavailable,
                None,
                "environment_missing",
            ),
            (
                "tasks.receipt_files_failed: disk full at /srv/private",
                DispatchFailed,
                None,
                "receipt_files_failed",
            ),
        ] {
            let failure = dispatch(message);
            assert_eq!(
                (
                    failure.reason,
                    failure.class.as_deref(),
                    failure.code.as_deref()
                ),
                (reason, class, Some(code))
            );
        }
        let generic = dispatch("untrusted");
        for suffix in [
            "",
            "tool (code) trailing",
            "tool ( code)",
            "tool (code )",
            "tool (code",
            "tool ()",
            "tool  (code)",
            "tool (TOKEN=synthetic-test-value)",
            "/srv/private (code)",
            "tool\n",
        ] {
            assert_eq!(
                dispatch(&format!("conn.prompt_refused: Conn refused {suffix}")),
                generic
            );
        }
        for message in [
            "prefix conn.provider_cli_missing:",
            "conn.instance_unavailable_extra:",
            "conn.prompt_refused: denied",
            "conn.other: Conn refused tool",
        ] {
            assert_eq!(dispatch(message), generic);
        }
    }

    #[test]
    fn turn_failure_words_never_carry_a_secret_or_free_text() {
        for kept in [
            "provider_error",
            "api_error_529",
            "serverOverloaded",
            "-32603",
        ] {
            assert_eq!(word(Some(kept)).as_deref(), Some(kept));
        }
        for dropped in [
            "",
            "  ",
            "Bearer synthetic-secret",
            "sk-ant-synthetic-secret-000000000000",
            "TOKEN=synthetic-test-value",
            "ghp_synthetic_test_value",
            "/srv/private/path",
            "retry later",
            &"x".repeat(orbit_redact::MAX_WORD + 1),
        ] {
            assert_eq!(word(Some(dropped)), None, "{dropped}");
        }
        assert_eq!(word(None), None);
    }
}
