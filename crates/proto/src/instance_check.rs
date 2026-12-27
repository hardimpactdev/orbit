//! The node order for checking a delivery in its restricted Instance.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, de};

/// Maximum time for the guest command, including checkout verification.
pub const TIMEOUT: Duration = Duration::from_secs(3600);

/// Checkout, commands and order transport margin.
pub const CHECK_BUDGET: Duration = Duration::from_secs(TIMEOUT.as_secs() + 30);

/// Entry points that run the full Project check at the repository root.
pub const REPORTING_COMMANDS: [&str; 2] = ["monorepo/task-check.sh", "./monorepo/task-check.sh"];

/// How one requested command settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Passed,
    Failed,
    NotRun,
    Covered,
}

/// The metadata safe to keep after discarding the output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommandRecord {
    pub id: String,
    pub command: String,
    pub status: CommandStatus,
    pub exit_code: Option<i64>,
    pub seconds: f64,
}

/// A command observation from the guest. Only the record goes into task checks.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    #[serde(flatten)]
    pub record: CommandRecord,
    pub output: String,
}

/// A full Git object ID from a task receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Commit(String);

impl Commit {
    pub fn parse(text: &str) -> Option<Self> {
        (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Commit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| de::Error::custom("expected a full Git commit SHA"))
    }
}

/// The two exact commits an implementer must bring together in a merge round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRound {
    pub head: Commit,
    pub base: Commit,
    pub base_branch: String,
}

pub use orbit_hub_operations::task::{ObjectiveResult, ObjectiveStatus};

/// An objective command relative to the root of the task checkout.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectiveCommand {
    pub id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

/// A Hub-selected command and verified-delivery target.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub instance_id: u64,
    pub candidate_commit: Commit,
    pub application: String,
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objectives: Vec<ObjectiveCommand>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_round: Option<MergeRound>,
    /// The task branch the checkout must have checked out, when the Hub names it. Older Hubs omit it and
    /// older agents ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// The pinned commit the pull request's diff starts at, when the Hub wants the candidate's UI classified
    /// ([`Checked::preview`]). Omitted when it does not, such as for an interactive task, a macOS runner or a delivery it
    /// already classified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_base: Option<Commit>,
}

/// The check's exit status and redacted output tail.
#[derive(Debug, Serialize, Deserialize)]
pub struct Checked {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deliverables: Vec<CommandResult>,
    /// The Project's own result when an objective changed the overall verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_exit_code: Option<i64>,
    pub exit_code: i64,
    pub output: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub objective_results: Vec<ObjectiveResult>,
    /// The structured report of `monorepo/task-check.sh --report`, when the Project command is that script and it wrote
    /// a report that agrees with its exit status. Older agents never send it, and a report this side cannot read is
    /// `None`, so either way the check settles as an ordinary failure.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_report"
    )]
    pub report: Option<CheckReport>,
    /// Which web views the candidate's complete diff touches. `None` when the order named no [`Check::preview_base`] or
    /// the diff could not be read: an unknown diff never means that there is no UI.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::preview::lenient"
    )]
    pub preview: Option<crate::preview::Preview>,
    /// What a capture of the running candidate showed. `None` when none ran.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::preview::lenient"
    )]
    pub capture: Option<crate::preview::Capture>,
}

/// The heading when a passing command left the checkout changed, which fails the check.
pub const AFTER_PASS_HEADING: &str =
    "The check command exited 0 but left the task checkout changed, so the check fails:";

/// Maximum bytes in each redacted objective output tail.
pub const OBJECTIVE_OUTPUT_BYTES: usize = 2048;

/// The most bytes of a raw report file an agent reads back.
pub const REPORT_BYTES: usize = 256 * 1024;
/// The most step summaries a report keeps.
pub const REPORT_STEPS: usize = 64;
/// The most characters of a step's group or label a report keeps.
pub const REPORT_TEXT: usize = 96;

/// The overall verdict of a task check report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    /// Every check passed (exit 0).
    Passed,
    /// An executed check failed (exit 1): the task agent's to repair.
    CheckFailure,
    /// A setup, infrastructure or usage failure (exit 2): no code change fixes it.
    SetupFailure,
}

impl CheckStatus {
    /// The exit status `monorepo/task-check.sh` answers with this verdict.
    pub fn exit_code(self) -> i64 {
        match self {
            Self::Passed => 0,
            Self::CheckFailure => 1,
            Self::SetupFailure => 2,
        }
    }
}

/// How many steps failed in each class.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckFailures {
    pub check: u32,
    pub setup: u32,
}

/// A step's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepResult {
    Passed,
    Failed,
    Skipped,
    Inapplicable,
    /// A result this side does not know.
    #[serde(other)]
    Other,
}

/// A failed step's class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Check,
    Setup,
    /// A class this side does not know.
    #[serde(other)]
    Other,
}

/// One step of a report: its group, its catalogue label and its result. Never its command, output or message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckStep {
    pub group: String,
    pub step: String,
    pub result: StepResult,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<f64>,
}

/// The bounded, redacted metadata of a `monorepo/task-check.sh --report` run: the verdict, its exit status, the failure
/// counts and at most [`REPORT_STEPS`] step summaries. It never carries raw commands, messages or output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckReport {
    pub status: CheckStatus,
    pub exit_code: i64,
    #[serde(default)]
    pub failures: CheckFailures,
    #[serde(default)]
    pub steps: Vec<CheckStep>,
}

impl CheckReport {
    /// The report in `raw`, the JSON file the script wrote, when it is one, bounded and redacted. `None` for anything
    /// else: an empty or oversized file, other JSON, or a verdict that disagrees with its own exit status or with
    /// `exit_code`, the status the command answered.
    pub fn parse(raw: &[u8], exit_code: i64) -> Option<Self> {
        if raw.is_empty() || raw.len() > REPORT_BYTES {
            return None;
        }
        let report: Self = serde_json::from_slice(raw).ok()?;
        (report.exit_code == exit_code)
            .then(|| report.bounded())
            .filter(Self::is_consistent)
    }

    /// Whether the verdict agrees with its own exit status.
    pub fn is_consistent(&self) -> bool {
        self.status.exit_code() == self.exit_code
    }

    /// Whether this is a valid setup-failure report for a command that answered `exit_code`.
    pub fn is_setup_failure(&self, exit_code: i64) -> bool {
        self.status == CheckStatus::SetupFailure
            && self.is_consistent()
            && self.exit_code == exit_code
    }

    /// The report with at most [`REPORT_STEPS`] steps, each group and label at most [`REPORT_TEXT`] characters of a
    /// plain set: anything else becomes `_`.
    #[must_use]
    pub fn bounded(mut self) -> Self {
        self.steps.truncate(REPORT_STEPS);
        for step in &mut self.steps {
            step.group = plain(&step.group);
            step.step = plain(&step.step);
            step.seconds = step
                .seconds
                .filter(|s| (0.0..=TIMEOUT.as_secs_f64()).contains(s));
        }
        self
    }
}

/// `text` cut to [`REPORT_TEXT`] characters, each outside letters, digits, spaces and `-_.:/()[]+,#` replaced with `_`.
fn plain(text: &str) -> String {
    text.chars()
        .take(REPORT_TEXT)
        .map(|c| {
            if c.is_ascii_alphanumeric() || " -_.:/()[]+,#".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// A report field that does not read as a [`CheckReport`] is `None`, never a failure of the whole answer.
fn lenient_report<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<CheckReport>, D::Error> {
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|value| serde_json::from_value::<CheckReport>(value).ok())
        .map(CheckReport::bounded))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        Check, CheckFailures, CheckReport, CheckStatus, Checked, FailureClass, REPORT_STEPS,
        REPORT_TEXT, StepResult,
    };

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn objective_check_wire_preserves_order_directories_and_outcomes() {
        let order = json!({"instance_id":7,"candidate_commit":SHA,"application":"/srv/workspace","command":null,
            "objectives":[{"id":"z","command":"exit 7","directory":"api"},{"id":"a","command":"true"}]});
        let reply = json!({"exit_code":7,"output":"","objective_results":[
            {"id":"z","status":"failed","exit_code":7,"output":"tail","seconds":0.04},
            {"id":"a","status":"passed","exit_code":0,"output":"","seconds":0.1}]});
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<Check>(order.clone()).unwrap()).unwrap(),
            order
        );
        assert_eq!(
            serde_json::to_value(serde_json::from_value::<Checked>(reply.clone()).unwrap())
                .unwrap(),
            reply
        );
    }

    #[test]
    fn objective_check_rejects_legacy_orders_but_reads_old_results() {
        for legacy in [json!([]), json!(null), json!([{"command":"true"}])] {
            let order = json!({"instance_id":7,"candidate_commit":SHA,"application":"/srv/workspace",
                "command":null,"objectives":[{"id":"test","command":"true"}],"deliverables":legacy});
            assert!(serde_json::from_value::<Check>(order).is_err());
        }
        let reply = json!({"exit_code":7,"output":"","deliverables":[
            {"id":"test","command":"exit 7","status":"failed","exit_code":7,"seconds":0.1,"output":"tail"}]});
        let checked: Checked = serde_json::from_value(reply.clone()).unwrap();
        assert_eq!(serde_json::to_value(checked).unwrap(), reply);
    }

    #[test]
    fn instance_check_deliverables_default_empty() {
        let order: Check = serde_json::from_value(json!({"instance_id":7,"candidate_commit":SHA,
            "application":"/srv/workspace","command":null}))
        .unwrap();
        let reply: Checked = serde_json::from_value(json!({"exit_code":0,"output":""})).unwrap();
        assert!(order.objectives.is_empty() && reply.deliverables.is_empty());
        assert_eq!(reply.project_exit_code, None);
    }

    #[test]
    fn the_branch_is_optional_on_the_wire_both_ways() {
        let older = json!({
            "instance_id": 7,
            "candidate_commit": SHA,
            "application": "/srv/workspace",
            "command": "true",
        });
        let check: Check = serde_json::from_value(older.clone()).unwrap();
        assert_eq!(check.branch, None);
        assert_eq!(
            serde_json::to_value(&check).unwrap(),
            older,
            "no branch key"
        );

        let mut newer = older;
        newer["branch"] = json!("task/7");
        let check: Check = serde_json::from_value(newer.clone()).unwrap();
        assert_eq!(check.branch.as_deref(), Some("task/7"));
        assert_eq!(serde_json::to_value(&check).unwrap(), newer);
    }

    #[test]
    fn step_timing_is_optional_and_bounded() {
        let old = json!({"group":"rust","step":"test","result":"passed"});
        let mut step: super::CheckStep = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(step.seconds, None);
        assert_eq!(serde_json::to_value(&step).unwrap(), old);
        step.seconds = Some(12.3);
        let wire = serde_json::to_value(&step).unwrap();
        assert_eq!(wire["seconds"], 12.3);
        assert_eq!(
            serde_json::from_value::<super::CheckStep>(wire).unwrap(),
            step
        );
        for bad in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 3601.0] {
            let mut report = setup_report();
            report.steps[0].seconds = Some(bad);
            assert_eq!(report.bounded().steps[0].seconds, None);
        }
    }

    fn setup_report() -> CheckReport {
        CheckReport {
            status: CheckStatus::SetupFailure,
            exit_code: 2,
            failures: CheckFailures { check: 0, setup: 1 },
            steps: vec![super::CheckStep {
                group: "task-check".into(),
                step: "setup".into(),
                result: StepResult::Failed,
                failure: Some(FailureClass::Setup),
                seconds: None,
            }],
        }
    }

    #[test]
    fn instance_check_report_round_trips_and_older_agents_default_to_none() {
        let checked = Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 2,
            output: "tail".into(),
            report: Some(setup_report()),
            preview: None,
            capture: None,
        };
        let wire = serde_json::to_value(&checked).unwrap();
        assert_eq!(wire["report"]["status"], "setup_failure");
        assert_eq!(wire["report"]["failures"], json!({"check": 0, "setup": 1}));
        let back: Checked = serde_json::from_value(wire).unwrap();
        assert_eq!(back.report, Some(setup_report()));

        // An older agent sends no report: it reads as `None` and is not written back.
        let older: Checked =
            serde_json::from_value(json!({"exit_code": 2, "output": "boom"})).unwrap();
        assert_eq!(older.report, None);
        assert_eq!(
            serde_json::to_value(&older).unwrap(),
            json!({"exit_code": 2, "output": "boom"})
        );
        // A report this side cannot read is `None`, never a failure of the answer.
        let odd: Checked = serde_json::from_value(
            json!({"exit_code": 2, "output": "", "report": {"status": "unheard_of", "exit_code": 2}}),
        )
        .unwrap();
        assert_eq!(odd.report, None);
    }

    #[test]
    fn instance_check_report_parse_keeps_only_bounded_consistent_metadata() {
        let raw = json!({
            "head": SHA,
            "status": "setup_failure",
            "exit_code": 2,
            "failures": {"check": 0, "setup": 1},
            "steps": [{"group": "task-check", "step": "setup", "result": "failed", "failure": "setup",
                       "message": "TOKEN=hunter2 cannot start cargo"}],
        });
        let bytes = serde_json::to_vec(&raw).unwrap();
        let report = CheckReport::parse(&bytes, 2).unwrap();
        assert_eq!(report, setup_report());
        assert!(report.is_setup_failure(2));
        assert!(!serde_json::to_string(&report).unwrap().contains("hunter2"));
        // The command's status must agree with the report, and the report with itself.
        assert_eq!(CheckReport::parse(&bytes, 1), None);
        let mut lying = raw.clone();
        lying["exit_code"] = json!(1);
        assert_eq!(
            CheckReport::parse(&serde_json::to_vec(&lying).unwrap(), 1),
            None
        );
        assert_eq!(CheckReport::parse(b"", 2), None);
        assert_eq!(CheckReport::parse(b"not json", 2), None);

        let mut flood = raw;
        flood["steps"] = json!((0..200)
            .map(|n| json!({"group": "g".repeat(500), "step": format!("s{n} token=x"), "result": "new"}))
            .collect::<Vec<_>>());
        let report = CheckReport::parse(&serde_json::to_vec(&flood).unwrap(), 2).unwrap();
        assert_eq!(report.steps.len(), REPORT_STEPS);
        assert_eq!(report.steps[0].group.len(), REPORT_TEXT);
        assert_eq!(report.steps[0].step, "s0 token_x");
        assert_eq!(report.steps[0].result, StepResult::Other);
    }
}
