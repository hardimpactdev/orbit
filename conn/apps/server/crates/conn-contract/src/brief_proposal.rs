//! `orbitTaskBriefProposal`: a reviewable Orbit task brief an agent proposes in a thread, before any Hub task exists.
//!
//! A proposal is never a task. It carries no task id, no task link and no Hub status, and it lives under its own
//! tool-output key, [`ORBIT_TASK_BRIEF_PROPOSAL_KEY`], never under `orbitTask`. Nothing here calls Hub or runs a
//! proposed command.
//!
//! The shape follows Hub's todo brief contract (`crates/ext-tasks/src/brief.rs`) and typed deliverables
//! (`crates/ext-tasks/src/deliverable.rs`), so a later Backlog submission sends it as it is:
//!
//! - a confirmed Project identity (`project.id`, `project.slug`), the `repo`, the `base_ref` and the full 40-character
//!   `base_commit` the work starts from;
//! - the brief as structured lists: `problem`, `expected_outcome`, `guardrails`, an optional `proof`, and
//!   `excluded_changes`. [`OrbitTaskBriefProposal::render_brief`] writes Hub's Markdown brief from them;
//! - either the task's own `deliverables` or ordered `subtasks`, each with a `slice` and its own deliverables.
//!
//! [`OrbitTaskBriefProposal::parse`] refuses a malformed proposal outright: an unknown field or contract version,
//! missing identity, a malformed SHA, an invalid deliverable, or a proposal over [`MAX_BRIEF_PROPOSAL_BYTES`]. It
//! never truncates. A well-formed proposal that Hub would not yet move to `todo` (no subtask, one subtask, an empty
//! section, a missing command deliverable, an `<Owner:` marker) is still valid: its `readiness` says it is not ready
//! and lists why, with Hub's error codes. A proposal cannot claim a readiness the rules do not give it.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The tool-output key a proposal travels under. Distinct from `orbitTask`, which only a created Hub task uses.
pub const ORBIT_TASK_BRIEF_PROPOSAL_KEY: &str = "orbitTaskBriefProposal";

/// The Conn Station tool that checks a proposal and returns it under [`ORBIT_TASK_BRIEF_PROPOSAL_KEY`]. It writes
/// nothing: no Hub request, no task id, no task link, no board change, and no proposed command runs.
pub const BRIEF_PROPOSAL_TOOL: &str = "propose_orbit_task_brief";

/// The proposal contract version this crate reads and writes.
pub const BRIEF_PROPOSAL_CONTRACT_VERSION: u32 = 1;

/// The largest proposal, as compact JSON with its `readiness`, that the contract accepts. Tool-output compaction keeps
/// a proposal up to this size whole instead of applying the generic metadata cap; a larger one is refused, never cut.
pub const MAX_BRIEF_PROPOSAL_BYTES: usize = 65_536;

/// Hub's limits (`crates/ext-tasks/src/tasks.rs` and `deliverable.rs`).
const TITLE_MAX: usize = 160;
const BRIEF_MAX: usize = 8000;
const MAX_SUBTASKS: usize = 50;
const DELIVERABLE_ID_MAX: usize = 64;
const DESCRIPTION_MAX: usize = 500;
const PATH_MAX: usize = 500;
const COMMAND_MAX: usize = 1000;
const MAX_PATHS: usize = 100;
/// Not Hub limits: bounds on the identity this contract adds.
const SLUG_MAX: usize = 100;
const REPO_MAX: usize = 200;
const REF_MAX: usize = 255;

/// The proposal envelope, as the wire carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrbitTaskBriefProposal {
    pub contract_version: u32,
    pub project: ProposalProject,
    /// The GitHub repository, `owner/name`.
    pub repo: String,
    /// The branch or ref the work starts from, such as `main`.
    pub base_ref: String,
    /// The full 40-character lower-case commit SHA `base_ref` pointed to when the proposal was made.
    pub base_commit: String,
    pub title: String,
    #[serde(default)]
    pub problem: Vec<String>,
    #[serde(default)]
    pub expected_outcome: Vec<String>,
    #[serde(default)]
    pub guardrails: Vec<Guardrail>,
    /// Manual verification steps, for work no command deliverable can prove. `None` when the brief has no `Proof`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proof: Option<Vec<String>>,
    /// The task's own deliverables. A task has these or subtasks, never both.
    #[serde(default)]
    pub deliverables: Vec<Deliverable>,
    /// Subtasks in position order.
    #[serde(default)]
    pub subtasks: Vec<ProposedSubtask>,
    /// Changes the work must not make, stated so a reviewer can see them.
    #[serde(default)]
    pub excluded_changes: Vec<String>,
    /// Whether Hub would move the proposed task to `todo`. Always computed by [`OrbitTaskBriefProposal::parse`].
    #[serde(default)]
    pub readiness: Readiness,
}

/// The confirmed Hub Project the task would belong to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposalProject {
    /// Hub's Project id, the `project_id` of `task:create`.
    pub id: i64,
    pub slug: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One guardrail, in the order the brief states it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guardrail {
    pub kind: GuardrailKind,
    pub text: String,
}

/// The kinds of guardrail Orbit briefs use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuardrailKind {
    Decided,
    MustHold,
    AcceptedLimit,
    OutOfScope,
}

impl GuardrailKind {
    /// The bold label the rendered brief gives the guardrail.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Decided => "Decided",
            Self::MustHold => "Must hold",
            Self::AcceptedLimit => "Accepted limits",
            Self::OutOfScope => "Out of scope",
        }
    }
}

/// One proposed subtask.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProposedSubtask {
    pub title: String,
    /// One-line scope of the subtask, Hub's `Slice` section. Empty while unwritten.
    #[serde(default)]
    pub slice: String,
    #[serde(default)]
    pub problem: Vec<String>,
    #[serde(default)]
    pub expected_outcome: Vec<String>,
    #[serde(default)]
    pub guardrails: Vec<Guardrail>,
    #[serde(default)]
    pub deliverables: Vec<Deliverable>,
}

/// A typed deliverable, the same shape Hub stores (`crates/ext-tasks/src/deliverable.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Deliverable {
    /// A path or glob the diff creates or modifies.
    File {
        id: String,
        description: String,
        path: String,
        change: FileChange,
    },
    /// A command the check runs that exits with 0. The proposal only describes it; nothing runs it.
    Command {
        id: String,
        description: String,
        command: String,
        #[serde(default = "default_directory")]
        directory: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fails_on_base: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        paths: Option<Vec<String>>,
    },
    /// An item the reviewer confirms.
    Review { id: String, description: String },
}

fn default_directory() -> String {
    ".".to_owned()
}

/// How a `file` deliverable's path changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Created,
    Modified,
    Any,
}

impl Deliverable {
    #[must_use]
    pub fn id(&self) -> &str {
        match self {
            Self::File { id, .. } | Self::Command { id, .. } | Self::Review { id, .. } => id,
        }
    }

    #[must_use]
    pub fn is_command(&self) -> bool {
        matches!(self, Self::Command { .. })
    }
}

/// Whether Hub would move the proposed task from `backlog` to `todo`, and what stops it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Readiness {
    pub ready: bool,
    pub issues: Vec<ReadinessIssue>,
}

/// One reason the proposed task is not ready, under the error code Hub's move to `todo` would answer with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadinessIssue {
    pub code: String,
    pub message: String,
}

/// One field a proposal gets wrong, such as `subtasks.1.deliverables.0.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FieldError {
    pub field: String,
    pub message: String,
}

/// Why a proposal was refused: every field problem found, at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProposalInvalid {
    pub errors: Vec<FieldError>,
}

impl fmt::Display for ProposalInvalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid orbitTaskBriefProposal: ")?;
        for (i, e) in self.errors.iter().enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            if e.field.is_empty() {
                f.write_str(&e.message)?;
            } else {
                write!(f, "{}: {}", e.field, e.message)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for ProposalInvalid {}

#[derive(Default)]
struct Errors(Vec<FieldError>);

impl Errors {
    fn add(&mut self, field: impl Into<String>, message: impl Into<String>) {
        self.0.push(FieldError {
            field: field.into(),
            message: message.into(),
        });
    }

    fn finish(self) -> Result<(), ProposalInvalid> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(ProposalInvalid { errors: self.0 })
        }
    }
}

fn join(at: &str, key: &str) -> String {
    if at.is_empty() {
        key.to_owned()
    } else {
        format!("{at}.{key}")
    }
}

impl OrbitTaskBriefProposal {
    /// Reads and checks a proposal from its wire JSON, and computes its `readiness`.
    ///
    /// # Errors
    ///
    /// Refuses, with every problem found, a proposal that is not the contract: an unknown or missing field, another
    /// contract version, a malformed identity or SHA, an invalid deliverable, a rendered brief over Hub's limit, a
    /// `readiness` that differs from the computed one, or JSON over [`MAX_BRIEF_PROPOSAL_BYTES`].
    pub fn parse(value: &Value) -> Result<Self, ProposalInvalid> {
        let refuse = |field: &str, message: String| ProposalInvalid {
            errors: vec![FieldError {
                field: field.to_owned(),
                message,
            }],
        };
        let size = serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_BRIEF_PROPOSAL_BYTES {
            return Err(refuse(
                "",
                format!(
                    "is {size} bytes; a proposal holds at most {MAX_BRIEF_PROPOSAL_BYTES} bytes of JSON"
                ),
            ));
        }
        match value.get("contract_version") {
            Some(v) if v.as_u64() == Some(u64::from(BRIEF_PROPOSAL_CONTRACT_VERSION)) => {}
            None => return Err(refuse("contract_version", "is required".to_owned())),
            Some(v) => {
                return Err(refuse(
                    "contract_version",
                    format!("is {v}; this reader knows version {BRIEF_PROPOSAL_CONTRACT_VERSION}"),
                ));
            }
        }
        let claimed = value.get("readiness").cloned();
        let mut proposal: Self =
            serde_json::from_value(value.clone()).map_err(|e| refuse("", e.to_string()))?;
        proposal.validate()?;
        proposal.readiness = proposal.compute_readiness();
        if let Some(claimed) = claimed {
            let matches = serde_json::from_value::<Readiness>(claimed)
                .is_ok_and(|claimed| claimed == proposal.readiness);
            if !matches {
                return Err(refuse(
                    "readiness",
                    "must match the readiness the proposal's contents give; leave it out to have it computed"
                        .to_owned(),
                ));
            }
        }
        let size = serde_json::to_vec(&proposal).map_or(usize::MAX, |bytes| bytes.len());
        if size > MAX_BRIEF_PROPOSAL_BYTES {
            return Err(refuse(
                "",
                format!(
                    "is {size} bytes with its readiness; a proposal holds at most {MAX_BRIEF_PROPOSAL_BYTES} bytes of JSON"
                ),
            ));
        }
        Ok(proposal)
    }

    /// The proposal's wire JSON.
    #[must_use]
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    fn validate(&self) -> Result<(), ProposalInvalid> {
        let mut e = Errors::default();
        if self.project.id < 1 {
            e.add(
                "project.id",
                "must be a Hub Project id, a whole number from 1",
            );
        }
        if !valid_slug(&self.project.slug) {
            e.add(
                "project.slug",
                format!(
                    "must be the Project's slug: 1 to {SLUG_MAX} lower-case letters, digits, '-', '_' or '.'"
                ),
            );
        }
        if let Some(name) = &self.project.name {
            line(&mut e, "project.name", name, TITLE_MAX);
        }
        if !valid_repo(&self.repo) {
            e.add(
                "repo",
                "must be a GitHub repository as owner/name, in letters, digits, '-', '_' or '.'",
            );
        }
        if !valid_ref(&self.base_ref) {
            e.add(
                "base_ref",
                format!(
                    "must be a git ref of 1 to {REF_MAX} characters with no blank, control character or '..', not starting with '-'"
                ),
            );
        }
        if !valid_sha(&self.base_commit) {
            e.add(
                "base_commit",
                "must be a full commit SHA: 40 lower-case hexadecimal characters",
            );
        }
        line(&mut e, "title", &self.title, TITLE_MAX);
        items(&mut e, "problem", &self.problem);
        items(&mut e, "expected_outcome", &self.expected_outcome);
        guardrails(&mut e, "guardrails", &self.guardrails);
        if let Some(proof) = &self.proof {
            items(&mut e, "proof", proof);
        }
        items(&mut e, "excluded_changes", &self.excluded_changes);
        if !self.deliverables.is_empty() && !self.subtasks.is_empty() {
            e.add(
                "subtasks",
                "a task takes either subtasks or its own deliverables, not both",
            );
        }
        deliverables(&mut e, "deliverables", &self.deliverables);
        if self.subtasks.len() > MAX_SUBTASKS {
            e.add(
                "subtasks",
                format!("must hold at most {MAX_SUBTASKS} subtasks"),
            );
        }
        for (i, subtask) in self.subtasks.iter().enumerate() {
            let at = format!("subtasks.{i}");
            line(&mut e, &join(&at, "title"), &subtask.title, TITLE_MAX);
            if !subtask.slice.is_empty() {
                line(&mut e, &join(&at, "slice"), &subtask.slice, BRIEF_MAX);
            }
            items(&mut e, &join(&at, "problem"), &subtask.problem);
            items(
                &mut e,
                &join(&at, "expected_outcome"),
                &subtask.expected_outcome,
            );
            guardrails(&mut e, &join(&at, "guardrails"), &subtask.guardrails);
            deliverables(&mut e, &join(&at, "deliverables"), &subtask.deliverables);
            let brief = subtask.render_brief();
            if brief.chars().count() > BRIEF_MAX {
                e.add(
                    at,
                    format!("renders a brief over Hub's {BRIEF_MAX} characters"),
                );
            }
        }
        if self.render_brief().chars().count() > BRIEF_MAX {
            e.add(
                "",
                format!("renders a task brief over Hub's {BRIEF_MAX} characters"),
            );
        }
        e.finish()
    }

    /// Hub's readiness rules (`readiness` in `crates/ext-tasks/src/brief.rs`) applied to the structured proposal:
    /// its shape, then its briefs, then its proof.
    #[must_use]
    pub fn compute_readiness(&self) -> Readiness {
        let mut issues = Vec::new();
        let mut issue = |code: &str, message: String| {
            issues.push(ReadinessIssue {
                code: code.to_owned(),
                message,
            });
        };
        let own = !self.deliverables.is_empty();
        if !own {
            match self.subtasks.len() {
                0 => issue(
                    "tasks.no_subtasks",
                    "A task leaves backlog with its own deliverables, or with at least two subtasks that each have deliverables.".to_owned(),
                ),
                1 => issue(
                    "tasks.one_subtask",
                    "A task leaves backlog with no subtask or with at least two. Fold the one subtask into the task: give the task its deliverables and no subtask.".to_owned(),
                ),
                _ => {
                    let missing: Vec<String> = self
                        .subtasks
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.deliverables.is_empty())
                        .map(|(i, s)| subtask_label(i, s))
                        .collect();
                    if !missing.is_empty() {
                        issue(
                            "tasks.subtask_deliverables_missing",
                            format!(
                                "Every subtask needs at least one deliverable before the task moves to todo. Missing: {}.",
                                missing.join(", ")
                            ),
                        );
                    }
                }
            }
        }
        for (name, list) in [
            ("Problem", self.problem.len()),
            ("Expected outcome", self.expected_outcome.len()),
            ("Guardrails", self.guardrails.len()),
        ] {
            if list == 0 {
                issue(
                    "tasks.brief_invalid",
                    format!("Task brief section {name} needs at least one list item."),
                );
            }
        }
        if has_owner_marker(&self.render_brief()) {
            issue(
                "tasks.brief_invalid",
                "Task brief contains an unresolved <Owner: question marker.".to_owned(),
            );
        }
        if !own && self.subtasks.len() >= 2 {
            for (i, subtask) in self.subtasks.iter().enumerate() {
                let label = subtask_label(i, subtask);
                if subtask.slice.trim().is_empty() {
                    issue(
                        "tasks.brief_invalid",
                        format!("Subtask {label} brief must include a non-empty Slice section."),
                    );
                }
                if has_owner_marker(&subtask.render_brief()) {
                    issue(
                        "tasks.brief_invalid",
                        format!(
                            "Subtask {label} brief contains an unresolved <Owner: question marker."
                        ),
                    );
                }
            }
        }
        let proof = self.proof.as_ref().is_some_and(|p| !p.is_empty());
        if !proof {
            if own {
                if !self.deliverables.iter().any(Deliverable::is_command) {
                    issue(
                        "tasks.command_deliverable_required",
                        "Task deliverables include no command deliverable and the task brief has no Proof section with a list item.".to_owned(),
                    );
                }
            } else {
                for (i, subtask) in self.subtasks.iter().enumerate() {
                    if !subtask.deliverables.is_empty()
                        && !subtask.deliverables.iter().any(Deliverable::is_command)
                    {
                        issue(
                            "tasks.command_deliverable_required",
                            format!(
                                "Subtask {} has no command deliverable and the task brief has no Proof section with a list item.",
                                subtask_label(i, subtask)
                            ),
                        );
                    }
                }
            }
        }
        Readiness {
            ready: issues.is_empty(),
            issues,
        }
    }

    /// The task brief Hub stores, in its todo brief template: `Problem`, `Expected outcome`, `Guardrails`, then
    /// `Proof` and `Excluded changes` when the proposal has them.
    #[must_use]
    pub fn render_brief(&self) -> String {
        let mut out = String::new();
        section(&mut out, "Problem", &self.problem);
        section(&mut out, "Expected outcome", &self.expected_outcome);
        guardrail_section(&mut out, &self.guardrails);
        if let Some(proof) = &self.proof {
            section(&mut out, "Proof", proof);
        }
        if !self.excluded_changes.is_empty() {
            section(&mut out, "Excluded changes", &self.excluded_changes);
        }
        out
    }
}

impl ProposedSubtask {
    /// The subtask brief Hub stores: `Slice` first, then the sections the subtask states.
    #[must_use]
    pub fn render_brief(&self) -> String {
        let mut out = String::new();
        if !self.slice.trim().is_empty() {
            out.push_str("**Slice:** ");
            out.push_str(&self.slice);
            out.push('\n');
        }
        if !self.problem.is_empty() {
            section(&mut out, "Problem", &self.problem);
        }
        if !self.expected_outcome.is_empty() {
            section(&mut out, "Expected outcome", &self.expected_outcome);
        }
        if !self.guardrails.is_empty() {
            guardrail_section(&mut out, &self.guardrails);
        }
        out
    }
}

fn subtask_label(i: usize, subtask: &ProposedSubtask) -> String {
    format!("{} \"{}\"", i + 1, subtask.title)
}

fn section(out: &mut String, name: &str, list: &[String]) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str("**");
    out.push_str(name);
    out.push_str(":**\n");
    for item in list {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
    }
}

fn guardrail_section(out: &mut String, list: &[Guardrail]) {
    let rendered: Vec<String> = list
        .iter()
        .map(|g| format!("**{}:** {}", g.kind.label(), g.text))
        .collect();
    section(out, "Guardrails", &rendered);
}

fn has_owner_marker(text: &str) -> bool {
    text.to_lowercase().contains("<owner:")
}

/// One line of text: not blank, at most `max` characters, and no line break or other control character, so it
/// cannot open a section of its own in the rendered brief.
fn line(e: &mut Errors, field: &str, text: &str, max: usize) {
    if text.trim().is_empty() {
        e.add(field, "is required");
    } else if text.chars().count() > max {
        e.add(field, format!("must be at most {max} characters"));
    } else if text.chars().any(char::is_control) {
        e.add(field, "must be one line with no control character");
    }
}

fn items(e: &mut Errors, field: &str, list: &[String]) {
    for (i, item) in list.iter().enumerate() {
        line(e, &format!("{field}.{i}"), item, BRIEF_MAX);
    }
}

fn guardrails(e: &mut Errors, field: &str, list: &[Guardrail]) {
    for (i, g) in list.iter().enumerate() {
        line(e, &format!("{field}.{i}.text"), &g.text, BRIEF_MAX);
    }
}

/// Hub's deliverable list checks (`parse_one` and `parse_at` in `crates/ext-tasks/src/deliverable.rs`).
fn deliverables(e: &mut Errors, field: &str, list: &[Deliverable]) {
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for (i, d) in list.iter().enumerate() {
        let at = format!("{field}.{i}");
        *seen.entry(d.id()).or_insert(0) += 1;
        let id = d.id();
        if id.trim().is_empty() {
            e.add(join(&at, "id"), "is required");
        } else if id.chars().count() > DELIVERABLE_ID_MAX {
            e.add(
                join(&at, "id"),
                format!("must be at most {DELIVERABLE_ID_MAX} characters"),
            );
        } else if !valid_id(id) {
            e.add(
                join(&at, "id"),
                "must be lower-case letters and digits in words joined by -",
            );
        }
        let description = match d {
            Deliverable::File { description, .. }
            | Deliverable::Command { description, .. }
            | Deliverable::Review { description, .. } => description,
        };
        text(e, &join(&at, "description"), description, DESCRIPTION_MAX);
        match d {
            Deliverable::File { path, .. } => {
                text(e, &join(&at, "path"), path, PATH_MAX);
                if !safe_path(path) {
                    e.add(
                        join(&at, "path"),
                        "must be relative to the repository and hold no .. segment",
                    );
                }
            }
            Deliverable::Command {
                command,
                directory,
                fails_on_base,
                paths,
                ..
            } => {
                text(e, &join(&at, "command"), command, COMMAND_MAX);
                if directory.chars().count() > PATH_MAX {
                    e.add(
                        join(&at, "directory"),
                        format!("must be at most {PATH_MAX} characters"),
                    );
                }
                if !safe_path(directory) {
                    e.add(
                        join(&at, "directory"),
                        "must be relative to the repository and hold no .. segment",
                    );
                }
                command_paths(
                    e,
                    &join(&at, "paths"),
                    *fails_on_base == Some(true),
                    paths.as_deref(),
                );
            }
            Deliverable::Review { .. } => {}
        }
    }
    let repeated: Vec<&str> = seen
        .iter()
        .filter(|(_, n)| **n > 1)
        .map(|(id, _)| *id)
        .collect();
    if !repeated.is_empty() {
        e.add(
            field,
            format!(
                "Each deliverable id must be unique within its list. Repeated: {}.",
                repeated.join(", ")
            ),
        );
    }
}

fn text(e: &mut Errors, field: &str, value: &str, max: usize) {
    if value.trim().is_empty() {
        e.add(field, "is required");
    } else if value.chars().count() > max {
        e.add(field, format!("must be at most {max} characters"));
    }
}

fn command_paths(e: &mut Errors, field: &str, fails_on_base: bool, paths: Option<&[String]>) {
    let Some(paths) = paths else {
        if fails_on_base {
            e.add(
                field,
                "must contain at least one path when fails_on_base is true",
            );
        }
        return;
    };
    if paths.len() > MAX_PATHS {
        e.add(field, format!("must hold at most {MAX_PATHS} paths"));
    }
    if fails_on_base && paths.is_empty() {
        e.add(
            field,
            "must contain at least one path when fails_on_base is true",
        );
    }
    for (i, p) in paths.iter().enumerate() {
        let at = format!("{field}.{i}");
        if p.trim().is_empty() || p.chars().count() > PATH_MAX || !safe_path(p) {
            e.add(
                at,
                format!(
                    "must be a repository-relative path of at most {PATH_MAX} characters with no .. segment"
                ),
            );
        } else if p.split('/').any(|s| s.is_empty() || s == ".") {
            e.add(
                at,
                format!("{p} is not a canonical repository-relative path"),
            );
        }
    }
}

/// Lower-case letters and digits in words joined by single dashes.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.split('-').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// Not absolute and no `..` segment.
fn safe_path(path: &str) -> bool {
    !path.starts_with('/') && !path.split('/').any(|segment| segment == "..")
}

fn valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= SLUG_MAX
        && slug.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.')
        })
}

fn valid_repo(repo: &str) -> bool {
    let name_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    repo.len() <= REPO_MAX
        && repo
            .split_once('/')
            .is_some_and(|(owner, name)| name_part(owner) && name_part(name))
}

fn valid_ref(git_ref: &str) -> bool {
    !git_ref.is_empty()
        && git_ref.len() <= REF_MAX
        && !git_ref.starts_with('-')
        && !git_ref.contains("..")
        && !git_ref.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn valid_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const SHA: &str = "adc09b33a9de0c95ed4b6efb506a56494ee1a947";

    fn command(id: &str) -> Value {
        json!({"type": "command", "id": id, "description": "Run the tests", "command": "cargo test"})
    }

    /// A proposal Hub would move to `todo`: two subtasks, each with a slice and a command deliverable.
    fn ready() -> Value {
        json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": SHA,
            "title": "Define the brief proposal contract",
            "problem": ["No typed brief proposal exists."],
            "expected_outcome": ["A versioned proposal contract."],
            "guardrails": [
                {"kind": "decided", "text": "Keep proposals distinct from tasks."},
                {"kind": "must_hold", "text": "Zero Hub requests."},
                {"kind": "out_of_scope", "text": "Hub endpoints."}
            ],
            "excluded_changes": ["No OpenAPI change."],
            "subtasks": [
                {
                    "title": "Wire types",
                    "slice": "Shared wire contract",
                    "deliverables": [command("contract-tests")]
                },
                {
                    "title": "Station tool",
                    "slice": "Non-writing tool",
                    "problem": ["No tool emits a proposal."],
                    "deliverables": [
                        command("mcp-tests"),
                        {"type": "file", "id": "catalog", "description": "Catalog row",
                         "path": "crates/conn-mcp/catalog.jsonl", "change": "modified"},
                        {"type": "review", "id": "no-hub", "description": "No Hub call"}
                    ]
                }
            ]
        })
    }

    fn errors(value: &Value) -> Vec<String> {
        OrbitTaskBriefProposal::parse(value)
            .expect_err("refused")
            .errors
            .into_iter()
            .map(|e| e.field)
            .collect()
    }

    fn codes(readiness: &Readiness) -> Vec<&str> {
        readiness.issues.iter().map(|i| i.code.as_str()).collect()
    }

    #[test]
    fn brief_proposal_round_trips_and_is_ready() {
        let proposal = OrbitTaskBriefProposal::parse(&ready()).expect("valid");
        assert!(proposal.readiness.ready, "{:?}", proposal.readiness);
        assert_eq!(proposal.contract_version, BRIEF_PROPOSAL_CONTRACT_VERSION);
        let wire = proposal.to_value();
        assert_eq!(wire["readiness"], json!({"ready": true, "issues": []}));
        assert_eq!(wire["subtasks"][0]["deliverables"][0]["directory"], ".");
        assert_eq!(wire["excluded_changes"], json!(["No OpenAPI change."]));
        // The wire form, readiness included, parses back to the same proposal.
        let again = OrbitTaskBriefProposal::parse(&wire).expect("round trip");
        assert_eq!(again, proposal);
        assert_eq!(again.to_value(), wire);
        // Never a task: no id, status or task link on the wire.
        for key in ["id", "status", "task_id", "taskId", "orbitTask"] {
            assert!(wire.get(key).is_none(), "{key}");
        }
        assert_ne!(ORBIT_TASK_BRIEF_PROPOSAL_KEY, "orbitTask");
    }

    #[test]
    fn brief_proposal_renders_hub_briefs() {
        let proposal = OrbitTaskBriefProposal::parse(&ready()).expect("valid");
        let brief = proposal.render_brief();
        assert_eq!(
            brief,
            "**Problem:**\n- No typed brief proposal exists.\n\n**Expected outcome:**\n- A versioned proposal contract.\n\n**Guardrails:**\n- **Decided:** Keep proposals distinct from tasks.\n- **Must hold:** Zero Hub requests.\n- **Out of scope:** Hub endpoints.\n\n**Excluded changes:**\n- No OpenAPI change.\n"
        );
        assert_eq!(
            proposal.subtasks[1].render_brief(),
            "**Slice:** Non-writing tool\n\n**Problem:**\n- No tool emits a proposal.\n"
        );
    }

    #[test]
    fn brief_proposal_refuses_identity_and_sha() {
        for (field, bad) in [
            ("base_commit", json!("adc09b33")),
            ("base_commit", json!(SHA.to_uppercase())),
            ("base_commit", json!(format!("{}g", &SHA[..39]))),
            ("base_commit", json!(format!("{SHA}0"))),
            ("repo", json!("orbit")),
            ("repo", json!("owner/")),
            ("repo", json!("a/b/c")),
            ("base_ref", json!("")),
            ("base_ref", json!("main..x")),
            ("base_ref", json!("-x")),
            ("title", json!("  ")),
            ("title", json!("two\nlines")),
        ] {
            let mut value = ready();
            value[field] = bad.clone();
            assert_eq!(errors(&value), vec![field.to_owned()], "{field} = {bad}");
        }
        for (pointer, bad, field) in [
            ("id", json!(0), "project.id"),
            ("slug", json!(""), "project.slug"),
            ("slug", json!("Has Space"), "project.slug"),
        ] {
            let mut value = ready();
            value["project"][pointer] = bad;
            assert_eq!(errors(&value), vec![field.to_owned()]);
        }
        // Missing identity is refused, not defaulted.
        for key in ["project", "repo", "base_ref", "base_commit", "title"] {
            let mut value = ready();
            value.as_object_mut().expect("object").remove(key);
            let refusal = OrbitTaskBriefProposal::parse(&value).expect_err(key);
            assert!(refusal.to_string().contains(key), "{refusal}");
        }
    }

    #[test]
    fn brief_proposal_refuses_unknown_fields_and_versions() {
        let mut value = ready();
        value["id"] = json!(6120);
        assert!(OrbitTaskBriefProposal::parse(&value).is_err(), "a task id");
        let mut value = ready();
        value["subtasks"][0]["status"] = json!("todo");
        assert!(OrbitTaskBriefProposal::parse(&value).is_err(), "a status");
        let mut value = ready();
        value["contract_version"] = json!(2);
        assert_eq!(errors(&value), vec!["contract_version".to_owned()]);
        value
            .as_object_mut()
            .expect("object")
            .remove("contract_version");
        assert_eq!(errors(&value), vec!["contract_version".to_owned()]);
    }

    #[test]
    fn brief_proposal_checks_deliverables_like_hub() {
        let mut value = ready();
        value["subtasks"][1]["deliverables"] = json!([
            {"type": "command", "id": "Bad_Id", "description": "x", "command": "true"},
            {"type": "file", "id": "a", "description": "x", "path": "../up", "change": "modified"},
            {"type": "command", "id": "a", "description": "x", "command": "true", "fails_on_base": true},
            {"type": "command", "id": "b", "description": "x", "command": "true", "paths": ["a//b"]},
        ]);
        assert_eq!(
            errors(&value),
            vec![
                "subtasks.1.deliverables.0.id",
                "subtasks.1.deliverables.1.path",
                "subtasks.1.deliverables.2.paths",
                "subtasks.1.deliverables.3.paths.0",
                "subtasks.1.deliverables",
            ]
        );
        let mut value = ready();
        value["subtasks"][0]["deliverables"][0]["change"] = json!("modified");
        assert!(
            OrbitTaskBriefProposal::parse(&value).is_err(),
            "a file field on a command"
        );
        let mut value = ready();
        value["subtasks"][1]["deliverables"][1]["change"] = json!("deleted");
        assert!(
            OrbitTaskBriefProposal::parse(&value).is_err(),
            "an unknown change"
        );
        let mut value = ready();
        value["deliverables"] = json!([command("own")]);
        assert_eq!(errors(&value), vec!["subtasks".to_owned()], "both shapes");
    }

    #[test]
    fn brief_proposal_keeps_excluded_changes() {
        let mut value = ready();
        value["excluded_changes"] = json!(["No GPUI change.", "No Swift change."]);
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("valid");
        assert_eq!(
            proposal.excluded_changes,
            ["No GPUI change.", "No Swift change."]
        );
        assert!(
            proposal
                .render_brief()
                .ends_with("**Excluded changes:**\n- No GPUI change.\n- No Swift change.\n")
        );
        value["excluded_changes"] = json!(["fine", ""]);
        assert_eq!(errors(&value), vec!["excluded_changes.1".to_owned()]);
        value
            .as_object_mut()
            .expect("object")
            .remove("excluded_changes");
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("optional");
        assert!(proposal.excluded_changes.is_empty());
        assert!(!proposal.render_brief().contains("Excluded changes"));
    }

    #[test]
    fn brief_proposal_represents_incomplete_proposals_honestly() {
        // Zero subtasks and no deliverables: valid, not ready.
        let mut value = ready();
        value["subtasks"] = json!([]);
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("valid draft");
        assert!(!proposal.readiness.ready);
        assert_eq!(codes(&proposal.readiness), ["tasks.no_subtasks"]);

        // One subtask: Hub never moves it to todo.
        let mut value = ready();
        value["subtasks"].as_array_mut().expect("list").truncate(1);
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("valid draft");
        assert_eq!(codes(&proposal.readiness), ["tasks.one_subtask"]);

        // Missing sections, slice, deliverables and an owner marker, each reported.
        let mut value = ready();
        value["problem"] = json!([]);
        value["guardrails"] = json!([]);
        value["expected_outcome"] = json!(["<Owner: which shape?>"]);
        value["subtasks"][0]["slice"] = json!("");
        value["subtasks"][1]["deliverables"] =
            json!([{"type": "review", "id": "r", "description": "x"}]);
        value["subtasks"]
            .as_array_mut()
            .expect("list")
            .push(json!({"title": "Third"}));
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("valid draft");
        assert!(!proposal.readiness.ready);
        assert_eq!(
            codes(&proposal.readiness),
            [
                "tasks.subtask_deliverables_missing",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.brief_invalid",
                "tasks.command_deliverable_required",
            ]
        );
        assert!(proposal.readiness.issues[0].message.contains("3 \"Third\""));

        // A Proof section stands in for command deliverables, as in Hub.
        let mut value = ready();
        value["subtasks"][0]["deliverables"] =
            json!([{"type": "review", "id": "r", "description": "x"}]);
        let not_proven = OrbitTaskBriefProposal::parse(&value).expect("valid");
        assert_eq!(
            codes(&not_proven.readiness),
            ["tasks.command_deliverable_required"]
        );
        value["proof"] = json!(["Open the card and read it."]);
        assert!(
            OrbitTaskBriefProposal::parse(&value)
                .expect("valid")
                .readiness
                .ready
        );

        // A task with its own deliverables needs no subtask.
        let mut value = ready();
        value["subtasks"] = json!([]);
        value["deliverables"] = json!([command("own")]);
        assert!(
            OrbitTaskBriefProposal::parse(&value)
                .expect("valid")
                .readiness
                .ready
        );
    }

    #[test]
    fn brief_proposal_cannot_claim_readiness() {
        let mut value = ready();
        value["subtasks"].as_array_mut().expect("list").truncate(1);
        value["readiness"] = json!({"ready": true, "issues": []});
        assert_eq!(errors(&value), vec!["readiness".to_owned()]);
        // The computed readiness itself is accepted back.
        value.as_object_mut().expect("object").remove("readiness");
        let wire = OrbitTaskBriefProposal::parse(&value)
            .expect("valid")
            .to_value();
        assert!(OrbitTaskBriefProposal::parse(&wire).is_ok());
    }

    #[test]
    fn brief_proposal_refuses_oversized_payloads() {
        // Over the proposal ceiling: refused whole, never cut down.
        let mut value = ready();
        value["subtasks"] = json!(
            (0..MAX_SUBTASKS)
                .map(|i| json!({
                    "title": format!("Subtask {i}"),
                    "slice": "x".repeat(1500),
                    "deliverables": [command("t")]
                }))
                .collect::<Vec<_>>()
        );
        let refusal = OrbitTaskBriefProposal::parse(&value).expect_err("oversized");
        assert_eq!(refusal.errors.len(), 1);
        assert!(refusal.errors[0].message.contains("65536"), "{refusal}");

        // A brief Hub would refuse is refused here, not truncated.
        let mut value = ready();
        value["problem"] = json!(["p".repeat(BRIEF_MAX)]);
        assert_eq!(errors(&value), vec![String::new()]);

        // Too many subtasks.
        let mut value = ready();
        value["subtasks"] = json!((0..=MAX_SUBTASKS)
            .map(|i| json!({"title": format!("S{i}"), "slice": "s", "deliverables": [command("t")]}))
            .collect::<Vec<_>>());
        assert_eq!(errors(&value), vec!["subtasks".to_owned()]);

        // A large proposal under the ceiling stays whole.
        let mut value = ready();
        value["problem"] = json!(
            (0..7)
                .map(|i| format!("{i} {}", "q".repeat(1000)))
                .collect::<Vec<_>>()
        );
        let proposal = OrbitTaskBriefProposal::parse(&value).expect("under the ceiling");
        assert_eq!(proposal.problem.len(), 7);
        assert!(serde_json::to_vec(&proposal).expect("json").len() > 8_192 - 1000);
    }
}
