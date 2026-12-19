//! Editing an accepted Orbit task brief proposal before any Hub task exists.
//!
//! - Edits are plain text, one list item per line, the same text the Mac editor shows. A leading `- ` or `* ` is
//!   dropped and blank lines are skipped. Guardrails read `Kind: text` (`Must hold: Never a task.`).
//! - [`revalidate`] puts the edited text into the original proposal and checks the result again with
//!   [`OrbitTaskBriefProposal::parse`], which also recomputes `readiness`. No contract rule lives here.
//! - Identity, `base_ref`, `base_commit`, deliverables and subtasks are never editable: they stay as the original
//!   proposal has them, so a branch that moves later never replaces the confirmed base.
//! - Nothing here saves a draft, calls Hub or runs a proposed command.

use conn_contract::brief_proposal::{FieldError, Guardrail, GuardrailKind, OrbitTaskBriefProposal};

/// The guardrail kinds in the order an editor line may name them.
const GUARDRAIL_KINDS: [GuardrailKind; 4] = [
    GuardrailKind::Decided,
    GuardrailKind::MustHold,
    GuardrailKind::AcceptedLimit,
    GuardrailKind::OutOfScope,
];

/// A proposal's editable text, one list item per line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BriefProposalFields {
    pub title: String,
    pub problem: String,
    pub expected_outcome: String,
    /// One guardrail per line: `Must hold: text`.
    pub guardrails: String,
    /// Empty: the brief has no `Proof` section.
    pub proof: String,
    pub excluded_changes: String,
}

impl BriefProposalFields {
    /// The editor text of `proposal`.
    #[must_use]
    pub fn of(proposal: &OrbitTaskBriefProposal) -> Self {
        Self {
            title: proposal.title.clone(),
            problem: proposal.problem.join("\n"),
            expected_outcome: proposal.expected_outcome.join("\n"),
            guardrails: proposal
                .guardrails
                .iter()
                .map(|g| format!("{}: {}", g.kind.label(), g.text))
                .collect::<Vec<_>>()
                .join("\n"),
            proof: proposal.proof.as_deref().unwrap_or_default().join("\n"),
            excluded_changes: proposal.excluded_changes.join("\n"),
        }
    }
}

/// The non-blank lines of `text`, trimmed, without a leading list marker.
#[must_use]
pub fn brief_list_items(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .map(|line| {
            line.strip_prefix("- ")
                .or_else(|| line.strip_prefix("* "))
                .unwrap_or(line)
                .trim()
        })
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Reads guardrail lines (`Kind: text`); a line without a known kind is a field error.
fn guardrail_items(text: &str) -> Result<Vec<Guardrail>, Vec<FieldError>> {
    let mut guardrails = Vec::new();
    let mut errors = Vec::new();
    for (i, line) in brief_list_items(text).into_iter().enumerate() {
        let parsed = GUARDRAIL_KINDS.iter().find_map(|kind| {
            let label = kind.label();
            let head = line.get(..label.len())?;
            let rest = line.get(label.len()..)?.trim_start().strip_prefix(':')?;
            head.eq_ignore_ascii_case(label).then(|| Guardrail {
                kind: *kind,
                text: rest.trim().to_owned(),
            })
        });
        match parsed {
            Some(guardrail) => guardrails.push(guardrail),
            None => errors.push(FieldError {
                field: format!("guardrails.{i}"),
                message: "must start with Decided:, Must hold:, Accepted limits: or Out of scope:"
                    .to_owned(),
            }),
        }
    }
    if errors.is_empty() {
        Ok(guardrails)
    } else {
        Err(errors)
    }
}

/// The proposal `fields` make of `original`, checked again by the contract with its readiness recomputed.
/// Identity, base, deliverables and subtasks stay as `original` has them.
///
/// # Errors
///
/// Every field problem the edited text has: a guardrail line without a known kind, or what
/// [`OrbitTaskBriefProposal::parse`] refuses.
pub fn revalidate(
    original: &OrbitTaskBriefProposal,
    fields: &BriefProposalFields,
) -> Result<OrbitTaskBriefProposal, Vec<FieldError>> {
    let guardrails = guardrail_items(&fields.guardrails)?;
    let mut value = original.to_value();
    let Some(object) = value.as_object_mut() else {
        return Err(vec![FieldError {
            field: String::new(),
            message: "the proposal is not an object".to_owned(),
        }]);
    };
    // Leave readiness out so the contract computes it from the edited contents.
    object.remove("readiness");
    object.insert("title".into(), fields.title.trim().into());
    object.insert("problem".into(), brief_list_items(&fields.problem).into());
    object.insert(
        "expected_outcome".into(),
        brief_list_items(&fields.expected_outcome).into(),
    );
    object.insert(
        "guardrails".into(),
        serde_json::to_value(guardrails).unwrap_or_default(),
    );
    let proof = brief_list_items(&fields.proof);
    if proof.is_empty() {
        object.remove("proof");
    } else {
        object.insert("proof".into(), proof.into());
    }
    object.insert(
        "excluded_changes".into(),
        brief_list_items(&fields.excluded_changes).into(),
    );
    OrbitTaskBriefProposal::parse(&value).map_err(|invalid| invalid.errors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn proposal() -> OrbitTaskBriefProposal {
        OrbitTaskBriefProposal::parse(&json!({
            "contract_version": 1,
            "project": {"id": 78, "slug": "orbit", "name": "Orbit"},
            "repo": "hardimpactdev/orbit",
            "base_ref": "main",
            "base_commit": "adc09b33a9de0c95ed4b6efb506a56494ee1a947",
            "title": "Restart reconstruction",
            "problem": ["Proposals vanish on restart."],
            "expected_outcome": ["The feed rebuilds them."],
            "guardrails": [{"kind": "must_hold", "text": "Never a task."}],
            "deliverables": [{"type": "command", "id": "tests", "description": "Tests pass",
                "command": "cargo test", "directory": "."}],
        }))
        .expect("valid proposal")
    }

    #[test]
    fn brief_proposal_edit_round_trips_without_change() {
        let original = proposal();
        let draft =
            revalidate(&original, &BriefProposalFields::of(&original)).expect("valid draft");
        assert_eq!(draft, original);
        assert!(draft.readiness.ready);
    }

    #[test]
    fn brief_proposal_edit_recomputes_readiness_and_keeps_the_base() {
        let original = proposal();
        let mut fields = BriefProposalFields::of(&original);
        fields.problem = "- First\n\n* Second\n".to_owned();
        fields.guardrails = "must hold: Never a task.\nOut of scope:Hub".to_owned();
        let draft = revalidate(&original, &fields).expect("valid draft");
        assert_eq!(draft.problem, ["First", "Second"]);
        assert_eq!(draft.guardrails[1].kind, GuardrailKind::OutOfScope);
        assert_eq!(draft.guardrails[1].text, "Hub");
        assert_eq!(draft.base_commit, original.base_commit);
        assert_eq!(draft.base_ref, original.base_ref);

        fields.problem.clear();
        let draft = revalidate(&original, &fields).expect("still a valid proposal");
        assert!(!draft.readiness.ready, "an empty Problem is not ready");
        assert!(
            draft
                .readiness
                .issues
                .iter()
                .any(|i| i.message.contains("Problem"))
        );

        fields.proof = "Open the app".to_owned();
        assert_eq!(
            revalidate(&original, &fields).expect("valid").proof,
            Some(vec!["Open the app".to_owned()])
        );
    }

    #[test]
    fn brief_proposal_edit_refuses_malformed_text() {
        let original = proposal();
        let mut fields = BriefProposalFields::of(&original);
        fields.guardrails = "Never a task.".to_owned();
        let errors = revalidate(&original, &fields).expect_err("no kind");
        assert_eq!(errors[0].field, "guardrails.0");

        let mut fields = BriefProposalFields::of(&original);
        fields.title = "x".repeat(400);
        let errors = revalidate(&original, &fields).expect_err("title over Hub's limit");
        assert!(errors.iter().any(|e| e.field == "title"), "{errors:?}");
    }
}
