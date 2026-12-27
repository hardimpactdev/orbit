//! The node order that runs one pinned external Swamp workflow in a restricted Instance, and the receipt it answers.
//!
//! The order is sealed: it carries a short-lived read-only GitHub token, which only the host uses. Every rule that both
//! sides rely on is here, so the Hub refuses an order the agent would refuse and never trusts a receipt the agent would
//! not have accepted. No refusal repeats a value from the order or the receipt.

use std::fmt;
use std::time::Duration;

use serde::de::value::MapAccessDeserializer;
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};
use zeroize::Zeroizing;

use crate::{ActionError, INSTANCE_WORKSPACE};

/// The one receipt version this contract reads.
pub const RECEIPT_VERSION: u32 = 1;
/// The most bytes of a raw receipt file.
pub const RECEIPT_BYTES: usize = 64 * 1024;
/// The most bytes of the runner's redacted output an answer carries, from the end.
pub const OUTPUT_BYTES: usize = 16 * 1024;
/// The most bytes of the runner's whole `--input` JSON. It travels as one argument, which Linux caps at 128 KiB.
pub const INPUT_BYTES: usize = 96 * 1024;

/// The shortest, longest and default time the runner may take.
pub const MIN_TIMEOUT_SECONDS: u64 = 60;
pub const MAX_TIMEOUT_SECONDS: u64 = 86_400;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 1800;
/// The order's time beside the runner: the host's fetch, the transfer into the Instance, verification and cleanup.
pub const ORDER_MARGIN: Duration = Duration::from_secs(15 * 60);

/// Input names only Orbit sets.
pub const RESERVED_INPUTS: [&str; 12] = [
    "request_id",
    "orbit_run_id",
    "orbit_schedule_id",
    "project_id",
    "project_slug",
    "repo",
    "default_branch",
    "workspace_path",
    "expected_base_commit",
    "receipt_path",
    "state_dir",
    "idempotency_key",
];

/// The most characters each free-text receipt field holds.
const PACKAGE_SUMMARY: usize = 1000;
const FAILED_COMMAND: usize = 512;
const SANITIZED_SUMMARY: usize = 2000;
const EVIDENCE_EXCERPT: usize = 4000;
const PR_TITLE: usize = 160;
const PR_BODY: usize = 16_000;

/// Refusal codes of `instance.workflow_run`.
pub mod error_code {
    /// The order breaks this contract. Nothing ran.
    pub const INPUT_INVALID: &str = "workflow.input_invalid";
    /// The Instance is no restricted task guest, so its guest may reach GitHub credentials. Nothing ran.
    pub const INSTANCE_UNRESTRICTED: &str = "workflow.instance_unrestricted";
    /// The host could not fetch the pinned commit of the workflow repository.
    pub const SOURCE_UNAVAILABLE: &str = "workflow.source_unavailable";
    /// The bundle could not be placed in the Instance.
    pub const STAGING_FAILED: &str = "workflow.staging_failed";
    /// The bundle has no executable `bin/swamp`, and `PATH` has no `swamp`.
    pub const RUNNER_MISSING: &str = "workflow.runner_missing";
    /// The runner could not be run to an exit status, or it failed without a valid receipt.
    pub const RUNNER_FAILED: &str = "workflow.runner_failed";
    /// The runner outlasted the order's `timeout_seconds` and was stopped.
    pub const TIMED_OUT: &str = "workflow.timed_out";
    /// The runner exited 0 without a valid receipt for this order.
    pub const INVALID_RECEIPT: &str = "workflow.invalid_receipt";
    /// The receipt's outcome needs a runner that exited 0.
    pub const INVALID_RECEIPT_EXIT_CODE: &str = "workflow.invalid_receipt_exit_code";
    /// The workspace is not in the state the receipt describes.
    pub const INVALID_WORKSPACE_STATE: &str = "workflow.invalid_workspace_state";
    /// The workflow ran, but its folder could not be removed from the Instance yet. The agent keeps trying.
    pub const CLEANUP_FAILED: &str = "workflow.cleanup_failed";
    /// The Hub received an answer that breaks this contract.
    pub const INVALID_REPLY: &str = "workflow.invalid_reply";
}

/// What Orbit knows about the run. The runner reads these fields as inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowContext {
    pub project_id: i64,
    pub project_slug: String,
    /// The Project's repository, `owner/name`.
    pub repo: String,
    pub default_branch: String,
    pub orbit_run_id: i64,
    pub orbit_schedule_id: i64,
    pub idempotency_key: Option<String>,
}

/// One run of a named workflow from a pinned commit of an external repository.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRun {
    pub instance_id: u64,
    pub request_id: String,
    /// The Instance's own branch, on which the workflow may commit.
    pub branch: String,
    /// The commit the workspace starts from: 40 lowercase hexadecimal digits.
    pub expected_base_commit: String,
    /// The workflow repository, `owner/name`.
    pub source_repo: String,
    /// The pinned commit of the workflow repository.
    pub source_commit: String,
    /// A read-only GitHub App token for `source_repo`. Only the host's fetch uses it.
    pub source_token: Zeroizing<String>,
    pub workflow: String,
    pub context: WorkflowContext,
    #[serde(default)]
    pub inputs: Map<String, Value>,
    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u64,
}

fn default_timeout_seconds() -> u64 {
    DEFAULT_TIMEOUT_SECONDS
}

/// Names the run without its token or its inputs.
impl fmt::Debug for WorkflowRun {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("WorkflowRun")
            .field("instance_id", &self.instance_id)
            .field("request_id", &self.request_id)
            .field("source_repo", &self.source_repo)
            .field("source_commit", &self.source_commit)
            .field("workflow", &self.workflow)
            .finish_non_exhaustive()
    }
}

fn invalid_input(what: &str) -> ActionError {
    ActionError::coded(error_code::INPUT_INVALID, what)
}

impl WorkflowRun {
    /// Reads and checks the order's params.
    ///
    /// # Errors
    /// `workflow.input_invalid`. The text never quotes the params, which hold the token.
    pub fn parse(params: &Value) -> Result<Self, ActionError> {
        let order = Self::deserialize(params).map_err(|_| {
            invalid_input("The params do not have the fields and types of the order.")
        })?;
        order.validate()?;
        Ok(order)
    }

    /// Checks every rule of the order.
    ///
    /// # Errors
    /// `workflow.input_invalid`, naming the field.
    pub fn validate(&self) -> Result<(), ActionError> {
        let context = &self.context;
        for (valid, what) in [
            (is_token(&self.request_id), "Invalid request_id."),
            (crate::is_valid_branch(&self.branch), "Invalid branch."),
            (
                is_commit(&self.expected_base_commit),
                "Invalid expected_base_commit.",
            ),
            (is_repository(&self.source_repo), "Invalid source_repo."),
            (is_commit(&self.source_commit), "Invalid source_commit."),
            (
                crate::github_credentials::valid_token(&self.source_token),
                "Invalid source_token.",
            ),
            (is_token(&self.workflow), "Invalid workflow name."),
            (is_repository(&context.repo), "Invalid context.repo."),
            (
                crate::is_valid_branch(&context.default_branch),
                "Invalid context.default_branch.",
            ),
            (
                !context.project_slug.is_empty(),
                "Invalid context.project_slug.",
            ),
            (
                !RESERVED_INPUTS
                    .iter()
                    .any(|name| self.inputs.contains_key(*name)),
                "The inputs name a field only Orbit sets.",
            ),
            (
                (MIN_TIMEOUT_SECONDS..=MAX_TIMEOUT_SECONDS).contains(&self.timeout_seconds),
                "Invalid timeout_seconds.",
            ),
        ] {
            if !valid {
                return Err(invalid_input(what));
            }
        }
        // The longest order id stands in for the real one, which the agent alone knows.
        if self.runner_input(&staging_dir(&"0".repeat(100))).len() > INPUT_BYTES {
            return Err(invalid_input("The inputs are too large."));
        }
        Ok(())
    }

    /// The HTTPS clone URL of the workflow repository.
    pub fn source_url(&self) -> String {
        format!("https://github.com/{}.git", self.source_repo)
    }

    /// The runner's `--input` JSON: the order's inputs, and Orbit's own fields over them. An absent `idempotency_key` is
    /// left out, as a workflow's input schema types it as a string.
    pub fn runner_input(&self, staging: &str) -> String {
        let WorkflowContext {
            project_id,
            project_slug,
            repo,
            default_branch,
            orbit_run_id,
            orbit_schedule_id,
            idempotency_key,
        } = &self.context;
        let mut input = self.inputs.clone();
        for (name, value) in [
            ("request_id", json!(self.request_id)),
            ("orbit_run_id", json!(orbit_run_id)),
            ("orbit_schedule_id", json!(orbit_schedule_id)),
            ("project_id", json!(project_id)),
            ("project_slug", json!(project_slug)),
            ("repo", json!(repo)),
            ("default_branch", json!(default_branch)),
            ("workspace_path", json!(INSTANCE_WORKSPACE)),
            ("expected_base_commit", json!(self.expected_base_commit)),
            ("receipt_path", json!(receipt_path(staging))),
            ("state_dir", json!(state_dir(staging))),
        ] {
            input.insert(name.into(), value);
        }
        if let Some(key) = idempotency_key {
            input.insert("idempotency_key".into(), json!(key));
        }
        Value::Object(input).to_string()
    }
}

/// The run's private folder in the Instance.
pub fn staging_dir(order_id: &str) -> String {
    format!("/tmp/orbit-workflow-{order_id}")
}

/// Where the workflow writes its receipt.
pub fn receipt_path(staging: &str) -> String {
    format!("{staging}/receipt.json")
}

/// Where the workflow keeps its state.
pub fn state_dir(staging: &str) -> String {
    format!("{staging}/state")
}

/// `^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`: never an option, `.` or `..`.
fn is_token(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_lower_hex(text: &str, digits: usize) -> bool {
    text.len() == digits && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A full SHA-1 object id other than Git's null id.
fn is_commit(text: &str) -> bool {
    is_lower_hex(text, 40) && text.bytes().any(|b| b != b'0')
}

/// A GitHub repository, `owner/name`.
fn is_repository(text: &str) -> bool {
    let part = |part: &str| {
        (1..=100).contains(&part.len())
            && !matches!(part, "." | "..")
            && !part.starts_with('-')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    text.split_once('/')
        .is_some_and(|(owner, name)| part(owner) && part(name))
}

/// How a workflow ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowOutcome {
    /// The Project is not one the workflow handles.
    Ineligible,
    /// There was nothing to change.
    Noop,
    /// The committed change may be published.
    ReadyForPr,
    /// The committed change needs repair.
    TestsFailed,
    /// No change to publish or repair.
    UpgradeFailed,
}

impl WorkflowOutcome {
    /// Whether the workflow committed a change.
    pub fn has_commit(self) -> bool {
        matches!(self, Self::ReadyForPr | Self::TestsFailed)
    }

    /// Whether only a runner that exited 0 may report this outcome. A failed runner never authorizes publication.
    pub fn needs_success(self) -> bool {
        matches!(self, Self::Ineligible | Self::Noop | Self::ReadyForPr)
    }
}

/// The canonical `receipt.json` a workflow writes, version [`RECEIPT_VERSION`]: a JSON object that names all 17 fields, a missing value
/// as `null`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, remote = "Self")]
pub struct WorkflowReceipt {
    pub schema_version: u32,
    pub request_id: String,
    pub outcome: WorkflowOutcome,
    pub base_commit: String,
    /// The workflow's commit: set for `ready_for_pr` and `tests_failed` only.
    #[serde(deserialize_with = "nullable")]
    pub head_commit: Option<String>,
    pub changed_files: Vec<String>,
    pub ecosystems: Vec<String>,
    #[serde(deserialize_with = "nullable")]
    pub package_summary: Option<String>,
    /// The SHA-256 of the whole patch: set for `ready_for_pr` and `tests_failed` only.
    #[serde(deserialize_with = "nullable")]
    pub patch_sha256: Option<String>,
    pub patch_bytes: u64,
    #[serde(deserialize_with = "nullable")]
    pub failed_command: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub exit_code: Option<i32>,
    pub sanitized_summary: String,
    #[serde(deserialize_with = "nullable")]
    pub evidence_excerpt: Option<String>,
    pub evidence_truncated: bool,
    /// Set for `ready_for_pr`.
    #[serde(deserialize_with = "nullable")]
    pub pr_title: Option<String>,
    /// Set for `ready_for_pr`.
    #[serde(deserialize_with = "nullable")]
    pub pr_body: Option<String>,
}

/// A field that may be `null` but not left out: with a deserializer of its own, serde gives a missing field no default.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

impl Serialize for WorkflowReceipt {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // The derived function of the same name, from `remote = "Self"`.
        Self::serialize(self, serializer)
    }
}

/// Reads an object only. A derived struct also reads a JSON array by position, which names no field.
impl<'de> Deserialize<'de> for WorkflowReceipt {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = WorkflowReceipt;

            fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
                out.write_str("a workflow receipt object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                WorkflowReceipt::deserialize(MapAccessDeserializer::new(map))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

impl WorkflowReceipt {
    /// Reads and checks a raw receipt file.
    ///
    /// # Errors
    /// The broken rule. The text never quotes the receipt, which an untrusted workflow wrote.
    pub fn parse(raw: &[u8]) -> Result<Self, &'static str> {
        if raw.len() > RECEIPT_BYTES {
            return Err("The receipt is larger than 64 KiB.");
        }
        let receipt: Self = serde_json::from_slice(raw)
            .map_err(|_| "The receipt does not have the fields and types of version 1.")?;
        receipt.validate()?;
        Ok(receipt)
    }

    /// Checks every rule a receipt meets on its own.
    ///
    /// # Errors
    /// The broken rule.
    pub fn validate(&self) -> Result<(), &'static str> {
        let within = |text: &Option<String>, limit: usize| {
            text.as_deref()
                .is_none_or(|text| text.chars().count() <= limit)
        };
        let commit = self.outcome.has_commit();
        for (valid, what) in [
            (
                self.schema_version == RECEIPT_VERSION,
                "The receipt's schema_version is not 1.",
            ),
            (
                is_token(&self.request_id),
                "The receipt's request_id is invalid.",
            ),
            (
                is_commit(&self.base_commit),
                "The receipt's base_commit is invalid.",
            ),
            (
                self.head_commit.as_deref().is_none_or(is_commit),
                "The receipt's head_commit is invalid.",
            ),
            (
                self.head_commit.is_some() == commit,
                "The receipt's head_commit does not fit its outcome.",
            ),
            (
                self.patch_sha256
                    .as_deref()
                    .is_none_or(|digest| is_lower_hex(digest, 64)),
                "The receipt's patch_sha256 is invalid.",
            ),
            (
                self.patch_sha256.is_some() == commit,
                "The receipt's patch_sha256 does not fit its outcome.",
            ),
            (
                self.outcome != WorkflowOutcome::ReadyForPr
                    || (self.pr_title.is_some() && self.pr_body.is_some()),
                "The receipt has no pull request title or body.",
            ),
            (
                within(&self.package_summary, PACKAGE_SUMMARY)
                    && within(&self.failed_command, FAILED_COMMAND)
                    && self.sanitized_summary.chars().count() <= SANITIZED_SUMMARY
                    && within(&self.evidence_excerpt, EVIDENCE_EXCERPT)
                    && within(&self.pr_title, PR_TITLE)
                    && within(&self.pr_body, PR_BODY),
                "A text of the receipt is too long.",
            ),
        ] {
            if !valid {
                return Err(what);
            }
        }
        Ok(())
    }

    /// Checks that the receipt answers the run `request_id` from `base_commit`.
    ///
    /// # Errors
    /// The field that names another run.
    pub fn answers(&self, request_id: &str, base_commit: &str) -> Result<(), &'static str> {
        if self.request_id != request_id {
            return Err("The receipt answers another request.");
        }
        if self.base_commit != base_commit {
            return Err("The receipt starts from another base commit.");
        }
        Ok(())
    }

    /// The receipt with `redact` applied to every free text, each still within its limit. The checked ids, commits and
    /// digest stay: a redactor cannot tell a patch digest from a credential.
    #[must_use]
    pub fn redacted(mut self, redact: impl Fn(&str) -> String) -> Self {
        for text in self.changed_files.iter_mut().chain(&mut self.ecosystems) {
            *text = redact(text);
        }
        for (text, limit) in [
            (&mut self.package_summary, PACKAGE_SUMMARY),
            (&mut self.failed_command, FAILED_COMMAND),
            (&mut self.pr_title, PR_TITLE),
            (&mut self.pr_body, PR_BODY),
        ] {
            if let Some(text) = text {
                *text = redact_within(text, limit, &redact).0;
            }
        }
        self.sanitized_summary =
            redact_within(&self.sanitized_summary, SANITIZED_SUMMARY, &redact).0;
        if let Some(text) = &mut self.evidence_excerpt {
            let (fitted, cut) = redact_within(text, EVIDENCE_EXCERPT, &redact);
            *text = fitted;
            self.evidence_truncated |= cut;
        }
        self
    }
}

/// `text` redacted, and cut from the end while a marker longer than what it replaced takes it past `limit`. What is left
/// is redacted again after each cut, so the cut never leaves half a marker that a later pass would grow.
fn redact_within(text: &str, limit: usize, redact: &impl Fn(&str) -> String) -> (String, bool) {
    let mut out = redact(text);
    let mut keep = limit;
    let mut cut = false;
    while out.chars().count() > limit {
        cut = true;
        out = redact(&out.chars().take(keep).collect::<String>());
        keep = keep.saturating_sub(16);
    }
    (out, cut)
}

/// What a finished run answers. A refused or failed run is an [`ActionError`] instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkflowReply {
    /// The verified, redacted receipt.
    pub receipt: WorkflowReceipt,
    /// The redacted end of the runner's output, at most [`OUTPUT_BYTES`].
    pub output_tail: String,
    /// The runner's own exit status.
    pub process_exit_code: i32,
}

impl WorkflowReply {
    /// Reads the output of the run `request_id` from `base_commit`, and checks every rule the Hub can check without the
    /// Instance.
    ///
    /// # Errors
    /// `workflow.invalid_reply`, or `workflow.invalid_receipt_exit_code` for an outcome a failed runner may not report.
    pub fn parse(output: Value, request_id: &str, base_commit: &str) -> Result<Self, ActionError> {
        let invalid = |what: &str| ActionError::coded(error_code::INVALID_REPLY, what);
        let reply: Self = serde_json::from_value(output)
            .map_err(|_| invalid("The node answered no workflow receipt."))?;
        reply
            .receipt
            .validate()
            .and_then(|()| reply.receipt.answers(request_id, base_commit))
            .map_err(invalid)?;
        if reply.output_tail.len() > OUTPUT_BYTES {
            return Err(invalid("The runner's output tail is too long."));
        }
        exit_allows(reply.receipt.outcome, reply.process_exit_code)?;
        Ok(reply)
    }
}

/// Refuses an outcome that a runner with this exit status may not report.
///
/// # Errors
/// `workflow.invalid_receipt_exit_code`.
pub fn exit_allows(outcome: WorkflowOutcome, exit_code: i32) -> Result<(), ActionError> {
    if exit_code != 0 && outcome.needs_success() {
        return Err(ActionError::coded(
            error_code::INVALID_RECEIPT_EXIT_CODE,
            format_args!(
                "The runner exited with {exit_code}, but its receipt reports an outcome only a successful run may report."
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "0123456789abcdef0123456789abcdef01234567";
    const HEAD: &str = "89abcdef0123456789abcdef0123456789abcdef";
    const TOKEN: &str = "ghs_syntheticWorkflowToken0123456789";
    const RECEIPT: &str = include_str!("../tests/fixtures/workflow-receipt.json");

    fn canonical() -> Value {
        serde_json::from_str(RECEIPT).unwrap()
    }

    fn parse(value: &Value) -> Result<WorkflowReceipt, &'static str> {
        WorkflowReceipt::parse(value.to_string().as_bytes())
    }

    /// The canonical receipt with `changes` over it.
    fn changed(changes: Value) -> Value {
        let mut value = canonical();
        for (name, change) in changes.as_object().unwrap() {
            value[name] = change.clone();
        }
        value
    }

    fn order() -> Value {
        json!({
            "instance_id": 7,
            "request_id": "run-42.1",
            "branch": "maintenance-42",
            "expected_base_commit": BASE,
            "source_repo": "example/maintenance",
            "source_commit": HEAD,
            "source_token": TOKEN,
            "workflow": "dependency-upgrade",
            "context": {
                "project_id": 3, "project_slug": "shop", "repo": "example/shop", "default_branch": "main",
                "orbit_run_id": 42, "orbit_schedule_id": 5, "idempotency_key": "nightly-42",
            },
            "inputs": {"ecosystems": ["composer"], "dry_run": false},
            "timeout_seconds": 600,
        })
    }

    #[test]
    fn the_canonical_receipt_round_trips_with_exactly_its_17_fields() {
        let receipt = parse(&canonical()).unwrap();
        assert_eq!(receipt.outcome, WorkflowOutcome::ReadyForPr);
        assert_eq!(serde_json::to_value(&receipt).unwrap(), canonical());
        assert_eq!(canonical().as_object().unwrap().len(), 17);
        assert!(parse(&changed(json!({"extra": 1}))).is_err());
        // Each field's type and nullability.
        for name in canonical().as_object().unwrap().keys() {
            let nullable = matches!(
                name.as_str(),
                "package_summary" | "failed_command" | "exit_code" | "evidence_excerpt"
            );
            let null = parse(&changed(json!({ name.as_str(): null })));
            assert_eq!(null.is_ok(), nullable, "{name} null");
            let object = parse(&changed(json!({ name.as_str(): {} })));
            assert!(object.is_err(), "{name} object");
            // A nullable field is named all the same.
            let mut short = canonical();
            short.as_object_mut().unwrap().remove(name);
            assert!(parse(&short).is_err(), "{name} left out");
        }
        // The same values by position name no field, on their own or in an answer.
        let fields = [
            "schema_version",
            "request_id",
            "outcome",
            "base_commit",
            "head_commit",
            "changed_files",
            "ecosystems",
            "package_summary",
            "patch_sha256",
            "patch_bytes",
            "failed_command",
            "exit_code",
            "sanitized_summary",
            "evidence_excerpt",
            "evidence_truncated",
            "pr_title",
            "pr_body",
        ];
        let positional: Value = fields
            .iter()
            .map(|name| canonical()[name].clone())
            .collect();
        assert!(parse(&positional).is_err());
        let reply = json!({"receipt": positional, "output_tail": "", "process_exit_code": 0});
        assert!(serde_json::from_value::<WorkflowReply>(reply).is_err());
    }

    #[test]
    fn head_patch_and_pull_request_fields_follow_the_outcome() {
        let none = json!({"head_commit": null, "patch_sha256": null, "patch_bytes": 0,
            "pr_title": null, "pr_body": null});
        for (outcome, commit) in [
            ("ineligible", false),
            ("noop", false),
            ("ready_for_pr", true),
            ("tests_failed", true),
            ("upgrade_failed", false),
        ] {
            let with = changed(json!({"outcome": outcome}));
            assert_eq!(parse(&with).is_ok(), commit, "{outcome} with a commit");
            let mut without = changed(none.clone());
            without["outcome"] = json!(outcome);
            assert_eq!(parse(&without).is_ok(), !commit, "{outcome} without one");
            // The commit and its patch come together.
            for field in ["head_commit", "patch_sha256"] {
                let mut half = with.clone();
                half[field] = Value::Null;
                assert!(parse(&half).is_err(), "{outcome} without {field}");
            }
        }
        for field in ["pr_title", "pr_body"] {
            let mut value = changed(json!({ field: null }));
            assert!(parse(&value).is_err(), "ready_for_pr without {field}");
            value["outcome"] = json!("tests_failed");
            assert!(parse(&value).is_ok(), "tests_failed without {field}");
        }
        assert!(parse(&changed(json!({"outcome": "published"}))).is_err());
    }

    #[test]
    fn a_receipt_is_bounded_and_its_ids_are_exact() {
        for (field, limit) in [
            ("package_summary", 1000),
            ("failed_command", 512),
            ("sanitized_summary", 2000),
            ("evidence_excerpt", 4000),
            ("pr_title", 160),
            ("pr_body", 16_000),
        ] {
            // Characters count, not bytes.
            assert!(parse(&changed(json!({ field: "é".repeat(limit) }))).is_ok());
            let long = parse(&changed(json!({ field: "é".repeat(limit + 1) })));
            assert_eq!(long, Err("A text of the receipt is too long."), "{field}");
        }
        for (field, value) in [
            ("schema_version", json!(2)),
            ("base_commit", json!(BASE.to_uppercase())),
            ("base_commit", json!(&BASE[1..])),
            ("head_commit", json!("0".repeat(40))),
            ("patch_sha256", json!("a".repeat(63))),
            ("request_id", json!("..")),
        ] {
            assert!(parse(&changed(json!({ field: value }))).is_err(), "{field}");
        }
        let mut raw = canonical().to_string().into_bytes();
        raw.resize(RECEIPT_BYTES, b' ');
        assert!(WorkflowReceipt::parse(&raw).is_ok());
        raw.push(b' ');
        assert_eq!(
            WorkflowReceipt::parse(&raw),
            Err("The receipt is larger than 64 KiB.")
        );
    }

    #[test]
    fn an_order_round_trips_and_defaults_its_timeout() {
        let parsed = WorkflowRun::parse(&order()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), order());
        assert!(!format!("{parsed:?}").contains(TOKEN));
        let mut short = order();
        short.as_object_mut().unwrap().remove("timeout_seconds");
        short.as_object_mut().unwrap().remove("inputs");
        let short = WorkflowRun::parse(&short).unwrap();
        assert_eq!(short.timeout_seconds, DEFAULT_TIMEOUT_SECONDS);
        assert!(short.inputs.is_empty());
    }

    #[test]
    fn an_order_refuses_each_bad_field_without_quoting_it() {
        let long = "a".repeat(129);
        let mut cases: Vec<(&str, Value)> = vec![
            ("branch", json!("-x")),
            ("expected_base_commit", json!(BASE.to_uppercase())),
            ("source_commit", json!("main")),
            ("source_token", json!("bad token")),
            ("source_token", json!({"nested": TOKEN})),
            ("inputs", json!(["a"])),
            ("inputs", json!({"note": "x".repeat(INPUT_BYTES)})),
            ("timeout_seconds", json!(59)),
            ("timeout_seconds", json!(86_401)),
            ("unknown", json!(TOKEN)),
        ];
        for name in [
            "", ".", "..", "-x", ".x", "_x", "a/b", "a b", "a\n", "é", &long,
        ] {
            cases.push(("workflow", json!(name)));
            cases.push(("request_id", json!(name)));
        }
        for repo in ["", "name", "a/b/c", "../b", "a/..", "a/", "-a/b", "a/b c"] {
            cases.push(("source_repo", json!(repo)));
        }
        assert_eq!(RESERVED_INPUTS.len(), 12);
        for reserved in RESERVED_INPUTS {
            cases.push(("inputs", json!({ reserved: "x" })));
        }
        for (field, value) in cases {
            let mut params = order();
            params[field] = value;
            let error = WorkflowRun::parse(&params).expect_err(field);
            assert_eq!(error.code(), error_code::INPUT_INVALID, "{field}");
            assert!(!error.message().contains(TOKEN), "{field}");
        }
        let mut context = order();
        context["context"]["extra"] = json!(1);
        assert!(WorkflowRun::parse(&context).is_err());
        for valid in ["a", "A.b_c-1", &long[1..]] {
            let mut params = order();
            params["workflow"] = json!(valid);
            params["request_id"] = json!(valid);
            assert!(WorkflowRun::parse(&params).is_ok(), "{valid}");
        }
    }

    #[test]
    fn the_runner_input_holds_every_reserved_field_and_never_the_token() {
        let mut run = WorkflowRun::parse(&order()).unwrap();
        let staging = staging_dir("op.1");
        let text = run.runner_input(&staging);
        assert!(!text.contains(TOKEN));
        let input: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            input,
            json!({
                "ecosystems": ["composer"], "dry_run": false,
                "request_id": "run-42.1", "orbit_run_id": 42, "orbit_schedule_id": 5,
                "project_id": 3, "project_slug": "shop", "repo": "example/shop", "default_branch": "main",
                "workspace_path": "/srv/workspace", "expected_base_commit": BASE,
                "receipt_path": "/tmp/orbit-workflow-op.1/receipt.json",
                "state_dir": "/tmp/orbit-workflow-op.1/state", "idempotency_key": "nightly-42",
            })
        );
        run.context.idempotency_key = None;
        assert!(!run.runner_input(&staging).contains("idempotency_key"));
    }

    #[test]
    fn redaction_keeps_the_ids_and_the_limits() {
        let mut value = changed(json!({
            "sanitized_summary": "k ".repeat(1000),
            "evidence_excerpt": "k ".repeat(2000),
            "pr_title": "k",
            "changed_files": ["k"],
        }));
        value["evidence_truncated"] = json!(false);
        let receipt = parse(&value)
            .unwrap()
            .redacted(|text| text.replace('k', "[REDACTED]"));
        assert_eq!(receipt.validate(), Ok(()));
        assert!(receipt.evidence_truncated);
        assert!(!receipt.sanitized_summary.contains('k'));
        assert_eq!(receipt.pr_title.as_deref(), Some("[REDACTED]"));
        assert_eq!(receipt.changed_files, ["[REDACTED]"]);
        assert_eq!(json!(receipt.patch_sha256), value["patch_sha256"]);
        assert_eq!(json!(receipt.head_commit), value["head_commit"]);
    }

    #[test]
    fn a_reply_is_checked_against_its_run() {
        let request = canonical()["request_id"].as_str().unwrap().to_owned();
        let reply = |outcome: &str, exit: i32| {
            json!({"receipt": changed(json!({"outcome": outcome})), "output_tail": "done",
                "process_exit_code": exit})
        };
        let read = |value: Value| WorkflowReply::parse(value, &request, BASE);
        assert_eq!(
            serde_json::to_value(read(reply("ready_for_pr", 0)).unwrap()).unwrap(),
            reply("ready_for_pr", 0)
        );
        assert!(read(reply("tests_failed", 1)).is_ok());
        assert_eq!(
            read(reply("ready_for_pr", 1)).unwrap_err().code(),
            error_code::INVALID_RECEIPT_EXIT_CODE
        );
        let refused = |value: Value, request: &str, base: &str| {
            WorkflowReply::parse(value, request, base)
                .unwrap_err()
                .code()
                .to_owned()
        };
        let good = reply("ready_for_pr", 0);
        for code in [
            refused(good.clone(), "other", BASE),
            refused(good.clone(), &request, HEAD),
            refused(json!({"exit_code": 0, "output": ""}), &request, BASE),
        ] {
            assert_eq!(code, error_code::INVALID_REPLY);
        }
    }
}
