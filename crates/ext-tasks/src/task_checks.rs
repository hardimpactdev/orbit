//! Durable Hub check settlements. The transient workflow forgets a check once the task moves on or ends; each
//! settlement is also kept here, inside the settlement's own transaction, so a task's evidence outlives it.
//!
//! A row keeps what the Hub decided, never the raw output: a run of Project or objective commands, a commandless
//! verification of the candidate, an unchanged-commit refusal that ran nothing, or an error. Each check Operation
//! settles one row. A settlement with no recorded Operation keeps at most one row per handoff, kind and commit, so a
//! replay never adds a second.
//!
//! Without a Project command nothing passed for the Project: a clean checkout and passing objective commands settle as
//! [`UNCONFIGURED`] with no exit code. Its summary is the one text of the warning that task evidence, the delivery stage,
//! the reviewer and the pull request show. A `passed` row from before that status stays as it was kept.
//!
//! A failed command run also keeps its failure class. It is `setup` only when the node sent a valid structured report of
//! `monorepo/task-check.sh` declaring a setup failure, never from the exit status alone: any other command exiting 2 is
//! an ordinary `check` failure. The report itself is kept bounded and redacted, as the node sent it ([`CheckReport`]).
//!
//! The independent reviewer is told what the check verified ([`Observation`]): the live settlement as it settles, or the
//! kept row of the same piece of work, delivery and commit when a later prompt is rebuilt. Only the live prompt
//! carries the bounded, redacted Project output tail ([`Output`]). Resends use that saved prompt, never a new log read.

use chrono::Utc;
use orbit_extension::{HostResult, Refusal};
use orbit_proto::instance_check::{
    CheckReport, Checked, CommandRecord, Commit, OBJECTIVE_OUTPUT_BYTES, ObjectiveCommand,
    ObjectiveResult, ObjectiveStatus, TIMEOUT,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::store::{sql, ts};

/// The node's answer when the candidate is not the clean, exact commit the check was ordered on.
const CANDIDATE_UNAVAILABLE: &str = "instance.check_candidate_unavailable";

/// The status of a verified delivery whose Project check command was not configured when its check was ordered.
pub(crate) const UNCONFIGURED: &str = "unconfigured";
/// What every reader of such a check is told first.
pub(crate) const UNCONFIGURED_WARNING: &str = "Warning — No Project check configured";

/// The most lines of a check's output tail an agent is shown: the last ones.
pub(crate) const OUTPUT_LINES: usize = 64;
/// The most characters of one output line an agent is shown.
pub(crate) const OUTPUT_LINE_CHARS: usize = 160;

/// What the Hub ordered for a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Project or objective commands at the candidate commit.
    Command,
    /// No Project or objective command. The node still verifies the checkout.
    Verification,
}

impl Kind {
    pub(crate) fn of(command: Option<&str>, objectives: &[ObjectiveCommand]) -> Self {
        if command.is_some() || !objectives.is_empty() {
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

    fn parse(text: &str) -> Option<Self> {
        match text {
            "command" => Some(Self::Command),
            "verification" => Some(Self::Verification),
            _ => None,
        }
    }
}

/// How a check Operation treated its delivery: what it ordered, and the refusal when it ran nothing.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Run {
    pub kind: Kind,
    /// Whether the order had a Project command. [`Kind::Command`] alone does not say so: objective commands are one too.
    pub project: bool,
    /// Why the delivery was refused without running the check: it names a commit that cannot have changed.
    pub refusal: Option<&'static str>,
}

impl Run {
    /// The run of exactly the commands that are ordered.
    pub(crate) fn of(
        command: Option<&str>,
        objectives: &[ObjectiveCommand],
        refusal: Option<&'static str>,
    ) -> Self {
        Self {
            kind: Kind::of(command, objectives),
            project: command.is_some(),
            refusal,
        }
    }
}

/// Bind the answer to the frozen checklist before either workflow or durable evidence can accept it.
/// Checkout refusals and drift can end a failed check before all the commands have run.
pub(crate) fn validate(
    items: Option<&[orbit_hub_operations::task::TaskObjective]>,
    mut checked: Checked,
) -> HostResult<Checked> {
    let invalid = || {
        Refusal::new(
            502,
            "instance.check_reply_invalid",
            "The Instance returned incomplete or inconsistent objective check evidence.",
        )
    };
    crate::objective::require(items).map_err(|_| invalid())?;
    let mut failure = None;
    let mut expected = crate::objective::commands(items);
    for result in &mut checked.objective_results {
        if failure.is_some()
            || expected.next().is_none_or(|(item, _)| item.id != result.id)
            || result.status != ObjectiveStatus::from_exit(result.exit_code)
            || !(0.0..=TIMEOUT.as_secs_f64()).contains(&result.seconds)
        {
            return Err(invalid());
        }
        result.output = orbit_redact::redact_tail_bytes(&result.output, OBJECTIVE_OUTPUT_BYTES);
        if result.exit_code != 0 {
            failure = Some(result.exit_code);
        }
    }
    let project = checked.project_exit_code.unwrap_or(checked.exit_code);
    let valid = if checked.exit_code == 0 {
        failure.is_none()
            && expected.next().is_none()
            && project == 0
            && checked
                .report
                .as_ref()
                .is_none_or(|report| report.is_consistent() && report.exit_code == 0)
    } else if let Some(code) = failure {
        code == checked.exit_code && checked.project_exit_code.is_none_or(|exit| exit == 0)
    } else {
        // Only a Project failure or a checkout refusal can precede the first objective.
        project == checked.exit_code
            && (checked.objective_results.is_empty()
                || (checked.exit_code == 1
                    && checked
                        .output
                        .contains(orbit_proto::instance_check::AFTER_PASS_HEADING)))
    };
    if !valid {
        return Err(invalid());
    }
    checked.report = checked.report.filter(|report| {
        report.is_consistent() && report.exit_code == project && (failure.is_none() || project == 0)
    });
    Ok(checked)
}

/// Why the validated answer `checked` fails an objective of `items`, with every affected ID, or `None` when its failure
/// is not an objective's: a failed Project check, or a refusal before any objective ran. The checkout is read before each
/// command, so one that changed after the objectives passed was changed by the last of them.
pub(crate) fn objective_defect(
    items: Option<&[orbit_hub_operations::task::TaskObjective]>,
    checked: &Checked,
) -> Option<String> {
    let last = checked
        .objective_results
        .last()
        .filter(|_| checked.exit_code != 0)?;
    let mut defect = if last.exit_code == 0 {
        format!("objective {} left the task checkout changed", last.id)
    } else {
        format!(
            "the command of objective {} exited with code {}",
            last.id, last.exit_code
        )
    };
    let skipped: Vec<_> = crate::objective::commands(items)
        .skip(checked.objective_results.len())
        .map(|(item, _)| item.id.as_str())
        .collect();
    if !skipped.is_empty() {
        defect.push_str("; not run after it: ");
        defect.push_str(&skipped.join(", "));
    }
    Some(defect)
}

/// The valid setup-failure report of `checked`, if it has one: the node's structured report declares a setup failure
/// that agrees with the command's status.
pub(crate) fn setup_failure(checked: &Checked) -> Option<&CheckReport> {
    checked.report.as_ref().filter(|report| {
        report.is_setup_failure(checked.project_exit_code.unwrap_or(checked.exit_code))
    })
}

/// One check settlement as it is kept.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Settlement {
    kind: Kind,
    pub(crate) status: &'static str,
    pub(crate) exit_code: Option<i64>,
    summary: String,
    /// `check` or `setup` for a failed run, else `None`.
    failure: Option<&'static str>,
    /// The bounded, redacted report as JSON, for a command run that sent one.
    report: Option<String>,
    pub objective_results: Vec<ObjectiveResult>,
}

impl Settlement {
    /// `passed` ran the Project command and `failed` a command or the verification. [`UNCONFIGURED`] means that all
    /// there was to verify passed, without a Project command. `refused` ran nothing, `unverified` means the node found
    /// no clean candidate at the commit, and `error` means the check could not run.
    pub(crate) fn of(run: Run, result: &HostResult<Checked>) -> Self {
        let objective_results = match (run.refusal, result) {
            (None, Ok(checked)) => checked.objective_results.clone(),
            _ => vec![],
        };
        let mut failure = None;
        let (status, exit_code, summary) = match (run.refusal, result) {
            (Some(reason), _) => ("refused", None, reason.to_owned()),
            (None, Ok(Checked { exit_code: 0, .. })) if !run.project => {
                (UNCONFIGURED, None, unconfigured(objective_results.len()))
            }
            (None, Ok(Checked { exit_code: 0, .. })) => (
                "passed",
                Some(0),
                if objective_results.is_empty() {
                    "The Project check passed.".to_owned()
                } else {
                    "The task check passed.".to_owned()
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
                    let name = if objective_results.is_empty() {
                        "Project"
                    } else {
                        "task"
                    };
                    format!("The {name} check exited with code {exit_code}.")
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
                    &orbit_redact::redact_credentials(&format!(
                        "{}: {}",
                        error.code, error.message
                    )),
                    crate::receipt::MAX_DIAGNOSIS,
                ),
            ),
        };
        // A report this side cannot write keeps none.
        let report =
            project_report(run, result).and_then(|report| serde_json::to_string(&report).ok());
        Self {
            kind: run.kind,
            status,
            exit_code,
            summary,
            failure,
            report,
            objective_results,
        }
    }
}

/// The warning of a verified delivery without a Project check, and what was verified: `commands` objective commands
/// passed on its clean checkout.
fn unconfigured(commands: usize) -> String {
    let passed = match commands {
        0 => "; no command ran".to_owned(),
        1 => " and 1 passing objective command".to_owned(),
        n => format!(" and {n} passing objective commands"),
    };
    format!("{UNCONFIGURED_WARNING}. Verified the clean checkout of the candidate commit{passed}.")
}

/// The bounded report of a run that was not refused. Only a Project command has one to give.
fn project_report(run: Run, result: &HostResult<Checked>) -> Option<CheckReport> {
    match (run.refusal, result) {
        (None, Ok(checked)) if run.project => checked.report.clone().map(bounded_report),
        _ => None,
    }
}

/// Redact before limiting label characters so a cut or replaced separator cannot hide a credential.
pub(crate) fn bounded_report(mut report: CheckReport) -> CheckReport {
    for step in report
        .steps
        .iter_mut()
        .take(orbit_proto::instance_check::REPORT_STEPS)
    {
        step.group = orbit_redact::redact_credentials(&step.group);
        step.step = orbit_redact::redact_credentials(&step.step);
    }
    report.bounded()
}

/// The tail of a check's raw output for review or repair: redacted, every control character replaced, at most
/// [`OUTPUT_LINES`] lines of at most [`OUTPUT_LINE_CHARS`] characters each. Bounded on its own, whatever the report says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub lines: Vec<String>,
    /// Earlier lines left out to keep the last [`OUTPUT_LINES`].
    pub omitted: usize,
}

impl Output {
    pub(crate) fn of(raw: &str) -> Self {
        Self::tail(raw, OUTPUT_LINES)
    }

    fn tail(raw: &str, limit: usize) -> Self {
        let redacted = orbit_redact::redact_credentials(raw);
        let mut lines: Vec<String> = redacted.lines().map(output_line).collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        let leading = lines.iter().take_while(|line| line.is_empty()).count();
        lines.drain(..leading);
        let omitted = lines.len().saturating_sub(limit);
        lines.drain(..omitted);
        Self { lines, omitted }
    }
}

/// One output line without control or line separator characters or trailing blanks, cut to [`OUTPUT_LINE_CHARS`].
fn output_line(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let line = line.trim_end();
    if line.chars().count() <= OUTPUT_LINE_CHARS {
        return line.to_owned();
    }
    let mut cut: String = line.chars().take(OUTPUT_LINE_CHARS - 1).collect();
    cut.push('…');
    cut
}

/// What the Hub's check of a delivered candidate verified, as the independent reviewer is told.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Observation {
    /// The delivery handoff the check settled.
    pub handoff: i64,
    pub commit: Commit,
    pub kind: Kind,
    /// As [`Settlement::of`] names it.
    pub status: String,
    pub exit_code: Option<i64>,
    pub summary: String,
    /// `check` or `setup` for a failed run.
    pub failure: Option<String>,
    /// The bounded, redacted report of a command run that sent one.
    pub report: Option<CheckReport>,
    pub objective_results: Vec<ObjectiveResult>,
    /// The live output tail; `None` when the observation is rebuilt from its kept row, which never holds output.
    pub output: Option<Output>,
}

impl Observation {
    /// The check of delivery `handoff` on `commit` as it settles: the same settlement [`record`] keeps, and the output
    /// tail of a run that was not refused.
    pub(crate) fn live(
        handoff: i64,
        commit: &Commit,
        run: Run,
        result: &HostResult<Checked>,
    ) -> Self {
        let settlement = Settlement::of(run, result);
        let output = match (run.refusal, result) {
            (None, Ok(checked)) => Some(Output::of(&checked.output)),
            _ => None,
        };
        Self {
            handoff,
            commit: commit.clone(),
            objective_results: settlement.objective_results,
            kind: settlement.kind,
            status: settlement.status.to_owned(),
            exit_code: settlement.exit_code,
            summary: settlement.summary,
            failure: settlement.failure.map(str::to_owned),
            report: project_report(run, result),
            output,
        }
    }

    /// Whether the delivery may go on to its draft: the check passed, or no Project command was ordered and every
    /// objective command of `items` passed.
    pub(crate) fn admits(
        &self,
        items: Option<&[orbit_hub_operations::task::TaskObjective]>,
    ) -> bool {
        settled_clean(&self.status, self.exit_code)
            && (self.status != UNCONFIGURED
                || self
                    .objective_results
                    .iter()
                    .map(|result| (result.id.as_str(), result.status, result.exit_code))
                    .eq(crate::objective::commands(items)
                        .map(|(item, _)| (item.id.as_str(), ObjectiveStatus::Passed, 0))))
    }

    /// The warning to show beside this check, when it ran without a Project command.
    pub(crate) fn warning(&self) -> Option<&str> {
        (self.status == UNCONFIGURED).then_some(self.summary.as_str())
    }

    /// What this check says about its commit in public text.
    pub(crate) fn statement(&self) -> String {
        let commit = self.commit.as_str();
        match self.warning() {
            Some(warning) => format!("{warning} Checked commit: {commit}."),
            None => format!("Local checks passed on {commit}."),
        }
    }
}

/// Whether a check settled with nothing against its commit: it passed, or it is [`UNCONFIGURED`], which has no exit code.
pub(crate) fn settled_clean(status: &str, exit_code: Option<i64>) -> bool {
    matches!(
        (status, exit_code),
        ("passed", Some(0)) | (UNCONFIGURED, None)
    )
}

/// The latest check of `task` that passed: its ID. An [`UNCONFIGURED`] one passed nothing.
pub(crate) async fn latest_passed(task: i64) -> HostResult<Option<i64>> {
    sql("SELECT max(id) FROM task_checks WHERE task_id = ?1 AND status = 'passed' AND exit_code = 0")?
        .bind(task)
        .scalar::<Option<i64>>()
        .await
        .map(Option::flatten)
        .map_err(crate::database_error)
}

/// The kept check of `commit` in piece of work `work` of task group `task`, for a rebuilt reviewer prompt: the latest
/// settlement of a delivery handoff of that same work and commit. A parent which adopted an
/// in-flight repair is pinned to that exact delivery until its next round. `None` when none is kept.
pub(crate) async fn observation(
    task: i64,
    work: i64,
    commit: &Commit,
) -> HostResult<Option<Observation>> {
    use crate::database_error as db;
    let rows = sql(
        "SELECT c.handoff_id, c.kind, c.status, c.exit_code, c.safe_summary, c.failure, c.report, c.objective_results
         FROM task_checks c
         JOIN task_handoffs h ON h.id = c.handoff_id AND h.task_id = c.task_id AND h.work_id = c.work_id
                              AND h.kind = 'delivery' AND h.commit_sha = c.commit_sha
         LEFT JOIN task_workflows w ON w.task_id=c.task_id AND ?1=?2
         WHERE c.task_id = ?1 AND c.commit_sha = ?3
           AND coalesce(json_extract(w.state,'$.review.migrated_delivery')=json_array(h.work_id,h.id), c.work_id=?2)
         ORDER BY c.id DESC LIMIT 1",
    )?
    .bind(task)
    .bind(work)
    .bind(commit.as_str())
    .select()
    .await
    .map_err(crate::database_error)?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let kind: String = row.try_get(1).map_err(db)?;
    let Some(kind) = Kind::parse(&kind) else {
        return Ok(None);
    };
    let status: String = row.try_get(2).map_err(db)?;
    if !matches!(
        status.as_str(),
        "passed" | UNCONFIGURED | "failed" | "refused" | "unverified" | "error"
    ) {
        return Ok(None);
    }
    Ok(Some(Observation {
        handoff: row.try_get(0).map_err(db)?,
        commit: commit.clone(),
        kind,
        status,
        exit_code: row.try_get(3).map_err(db)?,
        summary: row.try_get(4).map_err(db)?,
        failure: row.try_get(5).map_err(db)?,
        report: row
            .try_get::<Option<String>>(6)
            .map_err(db)?
            .and_then(|report| serde_json::from_str::<CheckReport>(&report).ok())
            .map(bounded_report),
        objective_results: stored_results(&row.try_get::<String>(7).map_err(db)?)?,
        output: None,
    }))
}

fn records(raw: &str) -> HostResult<Vec<CommandRecord>> {
    serde_json::from_str(raw)
        .map_err(|_| crate::database_error(laravel::Error::msg("Invalid task check deliverables.")))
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
             failure, report, objective_results)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT DO NOTHING"
    } else {
        // A settlement without its Operation repeats one already kept for this delivery and commit.
        "INSERT INTO task_checks
            (task_id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code, safe_summary, created_at,
             failure, report, objective_results)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13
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
        .bind(json!(settlement.objective_results).to_string())
        .statement()
        .await
        .map_err(crate::database_error)?;
    Ok(())
}

/// The kept Hub checks of task group `group`, or of its piece of work `work` only, oldest first.
pub(crate) async fn list(group: i64, work: Option<i64>) -> HostResult<Vec<Value>> {
    sql(
        "SELECT id, work_id, handoff_id, operation_id, kind, commit_sha, status, exit_code, safe_summary, created_at,
                failure, report, objective_results, deliverables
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
            "failure": row.try_get::<Option<String>>(10).map_err(db)?,
            "objective_results": stored_results(&row.try_get::<String>(12).map_err(db)?)?,
            "deliverables": records(&row.try_get::<String>(13).map_err(db)?)?,
            "report": row
                .try_get::<Option<String>>(11)
                .map_err(db)?
                .and_then(|report| serde_json::from_str::<Value>(&report).ok()),
        }))
    })
    .collect()
}

fn stored_results(raw: &str) -> HostResult<Vec<ObjectiveResult>> {
    serde_json::from_str(raw).map_err(|_| {
        Refusal::new(
            500,
            "tasks.check_invalid",
            "Invalid stored objective check results.",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objective_check_rejects_missing_reordered_and_inconsistent_success() {
        let items = crate::objective::from_stored(
            &json!([
                {"id":"a","position":1,"title":"A","verify_command":"true"},
                {"id":"b","position":2,"title":"B","verify_command":"true"}
            ])
            .to_string(),
        )
        .unwrap();
        let a = json!({"id":"a","status":"passed","exit_code":0,"output":"","seconds":0.5});
        let mut b = a.clone();
        b["id"] = json!("b");
        let answer = |results: Value| {
            serde_json::from_value::<Checked>(
                json!({"exit_code":0,"output":"","objective_results":results}),
            )
            .unwrap()
        };
        for results in [
            json!([]),
            json!([a]),
            json!([a, a]),
            json!([b, a]),
            json!([a, b, a]),
        ] {
            assert!(validate(Some(&items), answer(results)).is_err());
        }
        for (field, value) in [
            ("id", json!("unknown")),
            ("exit_code", json!(7)),
            ("status", json!("failed")),
            ("seconds", json!(-1)),
        ] {
            let mut bad = b.clone();
            bad[field] = value;
            assert!(validate(Some(&items), answer(json!([a, bad]))).is_err());
        }
        let failed = json!({"id":"a","status":"failed","exit_code":7,"output":"","seconds":0.5});
        let mut prefix = answer(json!([failed]));
        prefix.exit_code = 7;
        prefix.project_exit_code = Some(0);
        prefix.report = Some(
            serde_json::from_value(json!({
                "status":"passed","exit_code":0,
                "steps":[{"group":"rust","step":"tests","result":"passed","seconds":2.5}]
            }))
            .unwrap(),
        );
        let mut prefix = validate(Some(&items), prefix).unwrap();
        assert_eq!(prefix.report.as_ref().unwrap().steps[0].seconds, Some(2.5));
        prefix.project_exit_code = Some(4);
        assert!(validate(Some(&items), prefix).is_err());
        for (code, results) in [
            (0, json!([failed])),
            (4, json!([failed])),
            (7, json!([failed, b])),
            (7, json!([a])),
            (7, json!([b])),
        ] {
            let mut bad = answer(results);
            bad.exit_code = code;
            assert!(validate(Some(&items), bad).is_err());
        }
        let mut drift = answer(json!([a]));
        drift.exit_code = 1;
        drift.output = orbit_proto::instance_check::AFTER_PASS_HEADING.into();
        assert!(validate(Some(&items), drift).is_ok());
        let mut project_failed = answer(json!([]));
        project_failed.exit_code = 4;
        assert_eq!(validate(Some(&items), project_failed).unwrap().exit_code, 4);
        assert!(validate(None, answer(json!([a]))).is_err());
        assert!(validate(None, answer(json!([]))).is_err());
        let notes = [crate::objective::review("review", "Inspect the outcome")];
        for command in [None, Some("true")] {
            let legacy = serde_json::from_value(json!({"exit_code":0,"output":""})).unwrap();
            let checked = validate(Some(&notes), legacy);
            let run = Run::of(command, &[], None);
            let settled = Settlement::of(run, &checked);
            assert_eq!(
                (settled.status, settled.exit_code),
                if command.is_some() {
                    ("passed", Some(0))
                } else {
                    (UNCONFIGURED, None)
                }
            );
            assert_eq!(run.kind == Kind::Command, command.is_some());
        }
    }

    /// Without a Project command only a clean run is `unconfigured`. Everything else keeps the status it has with one.
    #[test]
    fn a_missing_project_command_changes_only_a_clean_settlement() {
        let objectives = [ObjectiveCommand {
            id: "a".into(),
            command: "true".into(),
            directory: None,
        }];
        let ran = |code: i64, output: &str| {
            Ok(serde_json::from_value::<Checked>(json!({
                "exit_code": code, "output": output,
                "report": {"status": "passed", "exit_code": 0},
                "objective_results": [{"id": "a", "status": ObjectiveStatus::from_exit(code),
                                       "exit_code": code, "output": "", "seconds": 0.5}],
            }))
            .unwrap())
        };
        let refused = |code: &'static str| Err(Refusal::new(422, code, "TOKEN=synthetic-value"));
        let heading = orbit_proto::instance_check::AFTER_PASS_HEADING;
        for (result, refusal, expected) in [
            (ran(7, ""), None, ("failed", Some(7))),
            (ran(1, heading), None, ("failed", Some(1))),
            (ran(1, ""), Some("Nothing changed."), ("refused", None)),
            (refused(CANDIDATE_UNAVAILABLE), None, ("unverified", None)),
            (refused("instance.exec_failed"), None, ("error", None)),
        ] {
            for command in [None, Some("true")] {
                let settled = Settlement::of(Run::of(command, &objectives, refusal), &result);
                assert_eq!((settled.status, settled.exit_code), expected);
                assert_eq!(settled.kind, Kind::Command);
                assert!(!settled.summary.contains("synthetic-value"));
                assert!(!settled.summary.contains(UNCONFIGURED_WARNING));
                assert!(!settled_clean(settled.status, settled.exit_code));
            }
        }
        for (command, status, exit_code) in [
            (None, UNCONFIGURED, None),
            (Some("true"), "passed", Some(0)),
        ] {
            let settled = Settlement::of(Run::of(command, &objectives, None), &ran(0, ""));
            assert_eq!((settled.status, settled.exit_code), (status, exit_code));
            assert_eq!(settled.report.is_some(), command.is_some());
            assert_eq!(settled.objective_results.len(), 1);
        }
    }

    /// A draft needs a result of every objective command of an `unconfigured` check, in order and passed.
    #[test]
    fn only_complete_unconfigured_evidence_admits_a_delivery() {
        let items = crate::objective::from_stored(
            &json!([
                {"id":"a","position":1,"title":"A","verify_command":"true"},
                {"id":"note","position":2,"title":"Note","verify_note":"Reads well."},
                {"id":"b","position":3,"title":"B","verify_command":"true"}
            ])
            .to_string(),
        )
        .unwrap();
        let result = |id: &str, code: i64| -> ObjectiveResult {
            serde_json::from_value(json!({"id": id, "status": ObjectiveStatus::from_exit(code),
                "exit_code": code, "output": "", "seconds": 0.5}))
            .unwrap()
        };
        let check = |status: &str, exit_code, objective_results| Observation {
            handoff: 1,
            commit: Commit::parse(&"a".repeat(40)).unwrap(),
            kind: Kind::Command,
            status: status.into(),
            exit_code,
            summary: unconfigured(2),
            failure: None,
            report: None,
            objective_results,
            output: None,
        };
        let both = || vec![result("a", 0), result("b", 0)];
        assert!(check(UNCONFIGURED, None, both()).admits(Some(&items)));
        assert!(check("passed", Some(0), both()).admits(Some(&items)));
        for results in [
            vec![],
            vec![result("a", 0)],
            vec![result("b", 0), result("a", 0)],
            vec![result("a", 0), result("b", 7)],
            vec![result("a", 0), result("b", 0), result("b", 0)],
        ] {
            assert!(!check(UNCONFIGURED, None, results).admits(Some(&items)));
        }
        for (status, exit_code) in [
            (UNCONFIGURED, Some(0)),
            ("passed", None),
            ("failed", Some(7)),
            ("refused", None),
            ("unverified", None),
            ("error", None),
        ] {
            assert!(!check(status, exit_code, both()).admits(Some(&items)));
        }
    }
}
