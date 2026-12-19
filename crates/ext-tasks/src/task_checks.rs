//! Durable Gateway check settlements. The transient workflow forgets a check once the task moves on or ends; each
//! settlement is also kept here, inside the settlement's own transaction, so a task's evidence outlives it.
//!
//! A row keeps what the Gateway decided, never the raw output: an actual run of the Project command, a commandless
//! verification of the candidate, an unchanged-commit refusal that ran nothing, or an error. Each check Operation
//! settles one row. A settlement with no recorded Operation keeps at most one row per handoff, kind and commit, so a
//! replay never adds a second.
//!
//! A failed command run also keeps its failure class. It is `setup` only when the node sent a valid structured report of
//! `monorepo/task-check.sh` declaring a setup failure, never from the exit status alone: any other command exiting 2 is
//! an ordinary `check` failure. The report itself is kept bounded and redacted, as the node sent it ([`CheckReport`]).

use chrono::Utc;
use orbit_extension::HostResult;
use orbit_proto::instance_check::{CheckReport, Checked, Commit};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::store::{sql, ts};

/// The node's answer when the candidate is not the clean, exact commit the check was ordered on.
const CANDIDATE_UNAVAILABLE: &str = "instance.check_candidate_unavailable";

/// What the Gateway ordered for a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The Project's `task_check` command at the candidate commit.
    Command,
    /// No Project command: the node verifies the candidate commit, its HEAD and a clean tree only.
    Verification,
}

impl Kind {
    pub(crate) fn of(command: Option<&str>) -> Self {
        if command.is_some() {
            Self::Command
        } else {
            Self::Verification
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Verification => "verification",
        }
    }
}

/// How a check Operation treated its delivery: what it ordered, and the refusal when it ran nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    pub kind: Kind,
    /// Why the delivery was refused without running the check: it names a commit that cannot have changed.
    pub refusal: Option<&'static str>,
}

/// The valid setup-failure report of `checked`, if it has one: the node's structured report declares a setup failure
/// that agrees with the command's status.
pub(crate) fn setup_failure(checked: &Checked) -> Option<&CheckReport> {
    checked
        .report
        .as_ref()
        .filter(|report| report.is_setup_failure(checked.exit_code))
}

/// One check settlement as it is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Settlement {
    kind: Kind,
    status: &'static str,
    exit_code: Option<i64>,
    summary: String,
    /// `check` or `setup` for a failed run, else `None`.
    failure: Option<&'static str>,
    /// The bounded, redacted report as JSON, for a command run that sent one.
    report: Option<String>,
}

impl Settlement {
    /// `passed` and `failed` ran the command or the verification, `refused` ran nothing, `unverified` means the node
    /// found no clean candidate at the commit, and `error` means the check could not run.
    pub(crate) fn of(run: Run, result: &HostResult<Checked>) -> Self {
        let mut failure = None;
        let (status, exit_code, summary) = match (run.refusal, result) {
            (Some(reason), _) => ("refused", None, reason.to_owned()),
            (None, Ok(Checked { exit_code: 0, .. })) => (
                "passed",
                Some(0),
                match run.kind {
                    Kind::Command => "The Project check passed.".to_owned(),
                    Kind::Verification => {
                        "The candidate commit verified. The Project has no check command."
                            .to_owned()
                    }
                },
            ),
            (None, Ok(checked)) => {
                let exit_code = checked.exit_code;
                let summary = if let Some(report) = setup_failure(checked) {
                    failure = Some("setup");
                    format!(
                        "The Project check could not set up: exit code {exit_code}, {} setup and {} check failures.",
                        report.failures.setup, report.failures.check
                    )
                } else {
                    failure = Some("check");
                    format!("The Project check exited with code {exit_code}.")
                };
                ("failed", Some(exit_code), summary)
            }
            (None, Err(error)) => (
                if error.code == CANDIDATE_UNAVAILABLE {
                    "unverified"
                } else {
                    "error"
                },
                None,
                crate::receipt::clip(
                    &format!("{}: {}", error.code, error.message),
                    crate::receipt::MAX_DIAGNOSIS,
                ),
            ),
        };
        // Only a command run that was not refused keeps its report; a report this side cannot write keeps none.
        let report = match (run.refusal, result) {
            (
                None,
                Ok(Checked {
                    report: Some(report),
                    ..
                }),
            ) => serde_json::to_string(&report.clone().bounded()).ok(),
            _ => None,
        };
        Self {
            kind: run.kind,
            status,
            exit_code,
            summary,
            failure,
            report,
        }
    }
}

/// Keeps `settlement` of the check of delivery `handoff` on `commit` in piece of work `work` of task group `task`.
/// Called inside the settlement's transaction; a replay of a settlement already kept changes nothing.
pub(crate) async fn record(
    task: i64,
    work: i64,
    handoff: i64,
    operation: Option<Uuid>,
    commit: &Commit,
    settlement: &Settlement,
) -> HostResult<()> {
    let query = if operation.is_some() {
        "INSERT INTO task_checks
            (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code, safe_summary, created_at,
             failure, report)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
         ON CONFLICT DO NOTHING"
    } else {
        // A settlement without its Operation repeats one already kept for this delivery and commit.
        "INSERT INTO task_checks
            (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code, safe_summary, created_at,
             failure, report)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
         WHERE NOT EXISTS (SELECT 1 FROM task_checks
                           WHERE task_id = ?1 AND handoff_id = ?3 AND kind = ?5 AND commit_sha = ?6)
         ON CONFLICT DO NOTHING"
    };
    sql(query)?
        .bind(task)
        .bind(work)
        .bind(handoff)
        .bind(operation.map(|id| id.to_string()))
        .bind(settlement.kind.as_str())
        .bind(commit.as_str())
        .bind(settlement.status)
        .bind(settlement.exit_code)
        .bind(&settlement.summary)
        .bind(ts(Utc::now()))
        .bind(settlement.failure)
        .bind(settlement.report.as_deref())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// The kept Gateway checks of task group `group`, or of its piece of work `work` only, oldest first.
pub(crate) async fn list(group: i64, work: Option<i64>) -> HostResult<Vec<Value>> {
    sql(
        "SELECT id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code, safe_summary, created_at
         FROM task_checks WHERE task_id = ?1 AND (?2 IS NULL OR work_id = ?2) ORDER BY id",
    )?
    .bind(group)
    .bind(work)
    .select()
    .await
    .map_err(crate::database_error)?
    .iter()
    .map(|row| {
        use crate::database_error as db;
        let work: i64 = row.try_get(1).map_err(db)?;
        Ok(json!({
            "id": row.try_get::<i64>(0).map_err(db)?,
            "subtask_id": (work != group).then_some(work),
            "handoff_id": row.try_get::<i64>(2).map_err(db)?,
            "operation_id": row.try_get::<Option<String>>(3).map_err(db)?,
            "kind": row.try_get::<String>(4).map_err(db)?,
            "commit": row.try_get::<String>(5).map_err(db)?,
            "status": row.try_get::<String>(6).map_err(db)?,
            "exit_code": row.try_get::<Option<i64>>(7).map_err(db)?,
            "summary": row.try_get::<String>(8).map_err(db)?,
            "created_at": row.try_get::<String>(9).map_err(db)?,
        }))
    })
    .collect()
}
