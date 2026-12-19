//! Accepted Orbit task brief proposals crossing the iOS boundary, and their Rust-checked edits.
//!
//! - [`FfiBriefProposal`] is a typed copy of the validated [`OrbitTaskBriefProposal`] the thread holds, with Hub's
//!   rendered Markdown brief. It reaches Swift as [`crate::FfiFeedDetail::BriefProposal`], never as a task: it has
//!   no task id, no task link and no Hub status.
//! - [`brief_proposal_revalidate`] checks an edit with the same contract Station uses
//!   ([`OrbitTaskBriefProposal::parse`] through [`conn_state::brief_proposal_edit::revalidate`]), recomputes
//!   `readiness` and renders the preview. Swift holds no contract rule of its own.
//! - The confirmed identity, `base_ref`, full `base_commit`, deliverables and subtasks always come from the
//!   original proposal. An edit never changes them.
//! - Nothing here saves a draft, writes to Hub, starts a task or runs a proposed command.

use conn_contract::brief_proposal::{
    Deliverable, FieldError, FileChange, Guardrail, GuardrailKind, OrbitTaskBriefProposal,
    ProposalProject, ProposedSubtask, Readiness, ReadinessIssue,
};
use conn_state::brief_proposal_edit::{BriefProposalFields, revalidate};

/// A proposed guardrail's kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiBriefGuardrailKind {
    Decided,
    MustHold,
    AcceptedLimit,
    OutOfScope,
}

impl From<GuardrailKind> for FfiBriefGuardrailKind {
    fn from(kind: GuardrailKind) -> Self {
        match kind {
            GuardrailKind::Decided => Self::Decided,
            GuardrailKind::MustHold => Self::MustHold,
            GuardrailKind::AcceptedLimit => Self::AcceptedLimit,
            GuardrailKind::OutOfScope => Self::OutOfScope,
        }
    }
}

impl From<FfiBriefGuardrailKind> for GuardrailKind {
    fn from(kind: FfiBriefGuardrailKind) -> Self {
        match kind {
            FfiBriefGuardrailKind::Decided => Self::Decided,
            FfiBriefGuardrailKind::MustHold => Self::MustHold,
            FfiBriefGuardrailKind::AcceptedLimit => Self::AcceptedLimit,
            FfiBriefGuardrailKind::OutOfScope => Self::OutOfScope,
        }
    }
}

/// One guardrail, with the bold label the rendered brief gives its kind (`Must hold`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiBriefGuardrail {
    pub kind: FfiBriefGuardrailKind,
    pub label: String,
    pub text: String,
}

/// How a `file` deliverable's path changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiBriefFileChange {
    Created,
    Modified,
    Any,
}

/// A typed deliverable, as Hub stores it. A proposal only describes a command; nothing runs it.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiBriefDeliverable {
    File {
        id: String,
        description: String,
        path: String,
        change: FfiBriefFileChange,
    },
    Command {
        id: String,
        description: String,
        command: String,
        directory: String,
        fails_on_base: Option<bool>,
        paths: Option<Vec<String>>,
    },
    Review {
        id: String,
        description: String,
    },
}

/// One proposed subtask in position order, with Hub's rendered subtask brief.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiBriefSubtask {
    pub title: String,
    /// Hub's `Slice` section. Empty while unwritten; readiness then says so.
    pub slice: String,
    pub problem: Vec<String>,
    pub expected_outcome: Vec<String>,
    pub guardrails: Vec<FfiBriefGuardrail>,
    pub deliverables: Vec<FfiBriefDeliverable>,
    pub brief_markdown: String,
}

/// One reason Hub would not yet move the proposed task to `todo`, under Hub's error code.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiBriefReadinessIssue {
    pub code: String,
    pub message: String,
}

/// Whether Hub would move the proposed task to `todo`. Always computed in Rust.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiBriefReadiness {
    pub ready: bool,
    pub issues: Vec<FfiBriefReadinessIssue>,
}

/// A validated Orbit task brief proposal. A valid proposal may still be incomplete: `readiness` lists why.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiBriefProposal {
    pub contract_version: u32,
    /// The confirmed Hub Project id, slug and optional name.
    pub project_id: i64,
    pub project_slug: String,
    pub project_name: Option<String>,
    /// `owner/name`.
    pub repo: String,
    pub base_ref: String,
    /// The full 40-character commit SHA `base_ref` pointed to when the proposal was made.
    pub base_commit: String,
    pub title: String,
    pub problem: Vec<String>,
    pub expected_outcome: Vec<String>,
    pub guardrails: Vec<FfiBriefGuardrail>,
    /// `None` when the brief has no `Proof` section.
    pub proof: Option<Vec<String>>,
    /// The task's own deliverables. Empty when the proposal has subtasks.
    pub deliverables: Vec<FfiBriefDeliverable>,
    pub subtasks: Vec<FfiBriefSubtask>,
    pub excluded_changes: Vec<String>,
    pub readiness: FfiBriefReadiness,
    /// Hub's Markdown task brief, as `render_brief` writes it.
    pub brief_markdown: String,
}

fn guardrail(g: &Guardrail) -> FfiBriefGuardrail {
    FfiBriefGuardrail {
        kind: g.kind.into(),
        label: g.kind.label().to_owned(),
        text: g.text.clone(),
    }
}

fn deliverable(d: &Deliverable) -> FfiBriefDeliverable {
    match d {
        Deliverable::File {
            id,
            description,
            path,
            change,
        } => FfiBriefDeliverable::File {
            id: id.clone(),
            description: description.clone(),
            path: path.clone(),
            change: match change {
                FileChange::Created => FfiBriefFileChange::Created,
                FileChange::Modified => FfiBriefFileChange::Modified,
                FileChange::Any => FfiBriefFileChange::Any,
            },
        },
        Deliverable::Command {
            id,
            description,
            command,
            directory,
            fails_on_base,
            paths,
        } => FfiBriefDeliverable::Command {
            id: id.clone(),
            description: description.clone(),
            command: command.clone(),
            directory: directory.clone(),
            fails_on_base: *fails_on_base,
            paths: paths.clone(),
        },
        Deliverable::Review { id, description } => FfiBriefDeliverable::Review {
            id: id.clone(),
            description: description.clone(),
        },
    }
}

fn contract_deliverable(d: &FfiBriefDeliverable) -> Deliverable {
    match d {
        FfiBriefDeliverable::File {
            id,
            description,
            path,
            change,
        } => Deliverable::File {
            id: id.clone(),
            description: description.clone(),
            path: path.clone(),
            change: match change {
                FfiBriefFileChange::Created => FileChange::Created,
                FfiBriefFileChange::Modified => FileChange::Modified,
                FfiBriefFileChange::Any => FileChange::Any,
            },
        },
        FfiBriefDeliverable::Command {
            id,
            description,
            command,
            directory,
            fails_on_base,
            paths,
        } => Deliverable::Command {
            id: id.clone(),
            description: description.clone(),
            command: command.clone(),
            directory: directory.clone(),
            fails_on_base: *fails_on_base,
            paths: paths.clone(),
        },
        FfiBriefDeliverable::Review { id, description } => Deliverable::Review {
            id: id.clone(),
            description: description.clone(),
        },
    }
}

fn contract_guardrails(list: &[FfiBriefGuardrail]) -> Vec<Guardrail> {
    list.iter()
        .map(|g| Guardrail {
            kind: g.kind.into(),
            text: g.text.clone(),
        })
        .collect()
}

impl From<&Readiness> for FfiBriefReadiness {
    fn from(readiness: &Readiness) -> Self {
        Self {
            ready: readiness.ready,
            issues: readiness
                .issues
                .iter()
                .map(|i| FfiBriefReadinessIssue {
                    code: i.code.clone(),
                    message: i.message.clone(),
                })
                .collect(),
        }
    }
}

impl From<&OrbitTaskBriefProposal> for FfiBriefProposal {
    fn from(p: &OrbitTaskBriefProposal) -> Self {
        Self {
            contract_version: p.contract_version,
            project_id: p.project.id,
            project_slug: p.project.slug.clone(),
            project_name: p.project.name.clone(),
            repo: p.repo.clone(),
            base_ref: p.base_ref.clone(),
            base_commit: p.base_commit.clone(),
            title: p.title.clone(),
            problem: p.problem.clone(),
            expected_outcome: p.expected_outcome.clone(),
            guardrails: p.guardrails.iter().map(guardrail).collect(),
            proof: p.proof.clone(),
            deliverables: p.deliverables.iter().map(deliverable).collect(),
            subtasks: p
                .subtasks
                .iter()
                .map(|s| FfiBriefSubtask {
                    title: s.title.clone(),
                    slice: s.slice.clone(),
                    problem: s.problem.clone(),
                    expected_outcome: s.expected_outcome.clone(),
                    guardrails: s.guardrails.iter().map(guardrail).collect(),
                    deliverables: s.deliverables.iter().map(deliverable).collect(),
                    brief_markdown: s.render_brief(),
                })
                .collect(),
            excluded_changes: p.excluded_changes.clone(),
            readiness: (&p.readiness).into(),
            brief_markdown: p.render_brief(),
        }
    }
}

impl FfiBriefProposal {
    /// The contract proposal this record copies. Readiness and rendered briefs are left out: [`revalidate`]
    /// computes them again, so a record Swift changed can never carry a readiness the contents do not give.
    fn to_contract(&self) -> OrbitTaskBriefProposal {
        OrbitTaskBriefProposal {
            contract_version: self.contract_version,
            project: ProposalProject {
                id: self.project_id,
                slug: self.project_slug.clone(),
                name: self.project_name.clone(),
            },
            repo: self.repo.clone(),
            base_ref: self.base_ref.clone(),
            base_commit: self.base_commit.clone(),
            title: self.title.clone(),
            problem: self.problem.clone(),
            expected_outcome: self.expected_outcome.clone(),
            guardrails: contract_guardrails(&self.guardrails),
            proof: self.proof.clone(),
            deliverables: self.deliverables.iter().map(contract_deliverable).collect(),
            subtasks: self
                .subtasks
                .iter()
                .map(|s| ProposedSubtask {
                    title: s.title.clone(),
                    slice: s.slice.clone(),
                    problem: s.problem.clone(),
                    expected_outcome: s.expected_outcome.clone(),
                    guardrails: contract_guardrails(&s.guardrails),
                    deliverables: s.deliverables.iter().map(contract_deliverable).collect(),
                })
                .collect(),
            excluded_changes: self.excluded_changes.clone(),
            readiness: Readiness {
                ready: false,
                issues: Vec::<ReadinessIssue>::new(),
            },
        }
    }
}

/// A proposal's editable text, one list item per line. Guardrails read `Must hold: text`; an empty `proof` means
/// the brief has no `Proof` section.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct FfiBriefProposalFields {
    pub title: String,
    pub problem: String,
    pub expected_outcome: String,
    pub guardrails: String,
    pub proof: String,
    pub excluded_changes: String,
}

impl From<BriefProposalFields> for FfiBriefProposalFields {
    fn from(f: BriefProposalFields) -> Self {
        Self {
            title: f.title,
            problem: f.problem,
            expected_outcome: f.expected_outcome,
            guardrails: f.guardrails,
            proof: f.proof,
            excluded_changes: f.excluded_changes,
        }
    }
}

impl From<FfiBriefProposalFields> for BriefProposalFields {
    fn from(f: FfiBriefProposalFields) -> Self {
        Self {
            title: f.title,
            problem: f.problem,
            expected_outcome: f.expected_outcome,
            guardrails: f.guardrails,
            proof: f.proof,
            excluded_changes: f.excluded_changes,
        }
    }
}

/// One field an edit gets wrong, such as `title` or `guardrails.1`. An empty field names the whole proposal.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiBriefFieldError {
    pub field: String,
    pub message: String,
}

impl From<FieldError> for FfiBriefFieldError {
    fn from(e: FieldError) -> Self {
        Self {
            field: e.field,
            message: e.message,
        }
    }
}

/// The result of checking an edit.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiBriefProposalEdit {
    /// The edited proposal with its readiness recomputed and its brief rendered. `None` when `errors` is not
    /// empty; the preview then keeps its last valid draft.
    pub draft: Option<FfiBriefProposal>,
    pub errors: Vec<FfiBriefFieldError>,
    /// The valid draft differs from the original proposal.
    pub edited: bool,
}

/// The editor text of `proposal`.
#[uniffi::export]
pub fn brief_proposal_fields(proposal: FfiBriefProposal) -> FfiBriefProposalFields {
    BriefProposalFields::of(&proposal.to_contract()).into()
}

/// Checks `fields` against `original` with the proposal contract, recomputes readiness and renders the preview.
/// Identity, base, deliverables and subtasks stay as `original` has them. Nothing is saved, sent or run.
#[uniffi::export]
pub fn brief_proposal_revalidate(
    original: FfiBriefProposal,
    fields: FfiBriefProposalFields,
) -> FfiBriefProposalEdit {
    let original = original.to_contract();
    match revalidate(&original, &fields.into()) {
        Ok(draft) => {
            let mut unchanged = original;
            unchanged.readiness = draft.readiness.clone();
            FfiBriefProposalEdit {
                edited: draft != unchanged,
                draft: Some((&draft).into()),
                errors: Vec::new(),
            }
        }
        Err(errors) => FfiBriefProposalEdit {
            draft: None,
            errors: errors.into_iter().map(Into::into).collect(),
            edited: true,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BASE: &str = "adc09b33a9de0c95ed4b6efb506a56494ee1a947";

    fn proposal(extra: serde_json::Value) -> OrbitTaskBriefProposal {
        let mut value = json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": BASE,
            "title": "Restart reconstruction",
            "problem": ["Proposals vanish on restart."],
            "expected_outcome": ["The feed rebuilds them."],
            "guardrails": [{"kind": "must_hold", "text": "Never a task."}],
            "excluded_changes": ["No Hub writes."],
        });
        for (key, v) in extra.as_object().expect("object") {
            value[key] = v.clone();
        }
        OrbitTaskBriefProposal::parse(&value).expect("valid proposal")
    }

    fn ready() -> OrbitTaskBriefProposal {
        proposal(json!({"deliverables": [
            {"type": "command", "id": "tests", "description": "Tests pass", "command": "cargo test",
             "directory": ".", "paths": ["crates"]},
            {"type": "file", "id": "doc", "description": "Doc", "path": "docs/a.md", "change": "modified"},
            {"type": "review", "id": "look", "description": "Looks right"},
        ]}))
    }

    #[test]
    fn brief_proposal_valid_projection_is_typed_and_lossless() {
        let original = ready();
        let ffi = FfiBriefProposal::from(&original);
        assert_eq!(ffi.project_id, 78);
        assert_eq!(ffi.project_name.as_deref(), Some("Orbit"));
        assert_eq!(ffi.base_ref, "main");
        assert_eq!(ffi.base_commit, BASE);
        assert!(ffi.readiness.ready);
        assert!(ffi.readiness.issues.is_empty());
        assert_eq!(ffi.guardrails[0].kind, FfiBriefGuardrailKind::MustHold);
        assert_eq!(ffi.guardrails[0].label, "Must hold");
        assert_eq!(ffi.excluded_changes, ["No Hub writes."]);
        assert_eq!(ffi.brief_markdown, original.render_brief());
        assert!(ffi.brief_markdown.contains("**Excluded changes:**"));
        assert!(
            matches!(&ffi.deliverables[0], FfiBriefDeliverable::Command { paths: Some(p), directory, .. }
            if p == &["crates"] && directory == ".")
        );
        assert!(matches!(
            &ffi.deliverables[1],
            FfiBriefDeliverable::File {
                change: FfiBriefFileChange::Modified,
                ..
            }
        ));
        assert!(
            matches!(&ffi.deliverables[2], FfiBriefDeliverable::Review { id, .. } if id == "look")
        );

        let mut back = ffi.to_contract();
        back.readiness = original.readiness.clone();
        assert_eq!(back, original, "the record copies every contract field");
        let detail = crate::FfiFeedDetail::from_detail(
            &conn_state::thread_feed::FeedDetail::BriefProposal(Box::new(original)),
        );
        assert!(
            matches!(detail, Some(crate::FfiFeedDetail::BriefProposal { proposal }) if proposal == ffi),
            "a proposal is its own detail, never a task"
        );
    }

    #[test]
    fn brief_proposal_incomplete_readiness_is_shown_with_its_issues() {
        let incomplete = proposal(json!({
            "problem": [],
            "subtasks": [
                {"title": "FFI", "slice": "", "deliverables": [
                    {"type": "review", "id": "look", "description": "Looks right"}]},
                {"title": "Swift", "slice": "Views", "deliverables": []},
            ],
        }));
        let ffi = FfiBriefProposal::from(&incomplete);
        assert!(!ffi.readiness.ready);
        let codes: Vec<&str> = ffi
            .readiness
            .issues
            .iter()
            .map(|i| i.code.as_str())
            .collect();
        assert!(
            codes.contains(&"tasks.subtask_deliverables_missing"),
            "{codes:?}"
        );
        assert!(codes.contains(&"tasks.brief_invalid"), "{codes:?}");
        assert!(
            codes.contains(&"tasks.command_deliverable_required"),
            "{codes:?}"
        );
        assert_eq!(ffi.subtasks.len(), 2);
        assert_eq!(ffi.subtasks[1].slice, "Views");
        assert!(
            ffi.subtasks[1]
                .brief_markdown
                .starts_with("**Slice:** Views")
        );

        // Editing in a Problem clears that issue but not the others.
        let mut fields = brief_proposal_fields(ffi.clone());
        fields.problem = "- Proposals vanish.".to_owned();
        let edit = brief_proposal_revalidate(ffi.clone(), fields);
        let draft = edit.draft.expect("valid draft");
        assert!(edit.edited);
        assert!(!draft.readiness.ready);
        assert!(
            !draft
                .readiness
                .issues
                .iter()
                .any(|i| i.message.contains("Problem"))
        );
        assert_eq!(draft.subtasks, ffi.subtasks, "subtasks are not editable");
    }

    #[test]
    fn brief_proposal_edit_round_trips_and_keeps_the_confirmed_base() {
        let ffi = FfiBriefProposal::from(&ready());
        let fields = brief_proposal_fields(ffi.clone());
        assert_eq!(fields.guardrails, "Must hold: Never a task.");
        let unchanged = brief_proposal_revalidate(ffi.clone(), fields.clone());
        assert_eq!(unchanged.draft.as_ref(), Some(&ffi));
        assert!(!unchanged.edited);
        assert!(unchanged.errors.is_empty());

        let mut edited = fields;
        edited.title = "  Rebuild proposals  ".to_owned();
        edited.problem.clear();
        edited.proof = "Open the app".to_owned();
        let edit = brief_proposal_revalidate(ffi.clone(), edited);
        let draft = edit.draft.expect("valid but incomplete");
        assert!(edit.edited);
        assert_eq!(draft.title, "Rebuild proposals");
        assert_eq!(draft.base_ref, ffi.base_ref);
        assert_eq!(draft.base_commit, BASE);
        assert_eq!(draft.deliverables, ffi.deliverables);
        assert!(!draft.readiness.ready);
        assert!(draft.brief_markdown.contains("**Proof:**\n- Open the app"));

        // A forged readiness in the original never survives: Rust computes it again.
        let mut forged = ffi.clone();
        forged.readiness.ready = false;
        forged.readiness.issues.push(FfiBriefReadinessIssue {
            code: "x".to_owned(),
            message: "y".to_owned(),
        });
        let fields = brief_proposal_fields(forged.clone());
        let edit = brief_proposal_revalidate(forged, fields);
        assert_eq!(edit.draft.expect("valid").readiness, ffi.readiness);
    }

    #[test]
    fn brief_proposal_malformed_edits_are_refused_with_field_errors() {
        let ffi = FfiBriefProposal::from(&ready());
        let mut fields = brief_proposal_fields(ffi.clone());
        fields.guardrails = "Never a task.".to_owned();
        let edit = brief_proposal_revalidate(ffi.clone(), fields);
        assert!(edit.draft.is_none());
        assert_eq!(edit.errors[0].field, "guardrails.0");

        let mut fields = brief_proposal_fields(ffi.clone());
        fields.title = "x".repeat(400);
        let edit = brief_proposal_revalidate(ffi.clone(), fields);
        assert!(edit.draft.is_none());
        assert!(edit.errors.iter().any(|e| e.field == "title"));

        // An original whose base Swift changed into something malformed is refused too.
        let mut bad = ffi;
        bad.base_commit = "main".to_owned();
        let fields = brief_proposal_fields(bad.clone());
        let edit = brief_proposal_revalidate(bad, fields);
        assert!(edit.draft.is_none());
        assert!(edit.errors.iter().any(|e| e.field == "base_commit"));
    }

    #[test]
    fn brief_proposal_snapshot_detail_stays_apart_from_tasks_and_work_groups() {
        let raw = conn_state_testkit::synthetic_thread_snapshot_json(
            conn_state_testkit::SyntheticThread {
                turns: 2,
                commands_per_turn: 1,
                command_output_bytes: 32,
                assistant_bytes: 48,
            },
        );
        let mut snapshot: serde_json::Value = serde_json::from_str(&raw).expect("snapshot");
        let original = ready();
        let tool = &mut snapshot["projection"]["visibleTurnItems"][1]["item"];
        tool["type"] = json!("dynamic_tool");
        tool["toolName"] = json!("mcp__conn__propose_orbit_task_brief");
        tool["output"] =
            json!({"orbitTaskBriefProposal": original.to_value(), "message": "Shown."});
        let mut state = conn_state::ThreadState::new("thread-1");
        assert!(state.apply(serde_json::from_value(snapshot).expect("stream item")));

        let ffi = crate::types::build_thread_snapshot(&state, None, &Default::default());
        let detail = &ffi.feed_details["turn-item:cmd-0-0"];
        assert!(
            matches!(detail, crate::FfiFeedDetail::BriefProposal { proposal }
                if proposal == &FfiBriefProposal::from(&original)),
            "{detail:?}"
        );
        assert!(
            !ffi.feed_details
                .values()
                .any(|d| matches!(d, crate::FfiFeedDetail::Task { .. })),
            "a proposal never becomes a task card"
        );
        assert_eq!(ffi.work_groups.len(), 1, "the proposal is not work");
        assert_eq!(ffi.work_groups[0].entry_ids, ["turn-item:cmd-1-0"]);
    }
}
