//! Read-only evaluator for an admitted, trusted equal-base proof interval.

use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use std::process::ExitCode;

const MAX_INPUT_BYTES: u64 = 8 * 1024 * 1024;
const PROOF_PREFIX: &str = "swamp/proof/";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    operation: u64,
    commit: String,
    base: String,
    all: bool,
    branch_head: String,
    compared_base: String,
    commit_tree: String,
    proof_tree: String,
    intervening: Vec<String>,
    paths: Vec<String>,
}

#[derive(Serialize)]
struct Selection {
    operation: u64,
    merge_base: String,
    selected: Vec<String>,
    proof_path_count: usize,
}

fn is_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn tree_path(path: &str) -> bool {
    path.strip_prefix(PROOF_PREFIX).is_some_and(|path| {
        !path.contains('\0') && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
    })
}

fn evaluate(mut evidence: Evidence) -> Option<Selection> {
    if evidence.operation == 0
        || evidence.all
        || !is_sha(&evidence.commit)
        || evidence.commit != evidence.base
        || evidence.commit != evidence.branch_head
        || evidence.base != evidence.compared_base
        || !is_sha(&evidence.commit_tree)
        || !is_sha(&evidence.proof_tree)
        || !evidence.intervening.is_empty()
        || !evidence.paths.iter().all(|path| tree_path(path))
    {
        return None;
    }

    evidence.paths.sort_unstable();
    if evidence.paths.windows(2).any(|paths| paths[0] == paths[1]) {
        return None;
    }

    // The verified interval has no intervening commits to contribute a selection on the tested tree.
    Some(Selection {
        operation: evidence.operation,
        merge_base: evidence.compared_base,
        selected: Vec::new(),
        proof_path_count: evidence.paths.len(),
    })
}

pub fn from_stdio() -> ExitCode {
    let mut input = Vec::new();
    if io::stdin()
        .take(MAX_INPUT_BYTES + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() as u64 > MAX_INPUT_BYTES
    {
        return ExitCode::FAILURE;
    }
    let selection = serde_json::from_slice(&input).ok().and_then(evaluate);
    match selection {
        Some(selection) if serde_json::to_writer(io::stdout().lock(), &selection).is_ok() => {
            ExitCode::SUCCESS
        }
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interval() -> Evidence {
        let commit = "a".repeat(40);
        Evidence {
            operation: 9,
            commit: commit.clone(),
            base: commit.clone(),
            all: false,
            branch_head: commit.clone(),
            compared_base: commit,
            commit_tree: "b".repeat(40),
            proof_tree: "c".repeat(40),
            intervening: Vec::new(),
            paths: vec!["swamp/proof/node/list.cases.yaml".to_owned()],
        }
    }

    #[test]
    fn skips_only_the_verified_interval() {
        let selection = evaluate(interval()).expect("verified interval");
        assert_eq!(selection.operation, 9);
        assert_eq!(selection.merge_base, "a".repeat(40));
        assert!(selection.selected.is_empty());
        assert_eq!(selection.proof_path_count, 1);
    }

    #[test]
    fn refuses_wrong_scope_or_stale_evidence() {
        let mut evidence = interval();
        evidence.all = true;
        assert!(evaluate(evidence).is_none());
        let mut evidence = interval();
        evidence.branch_head = "b".repeat(40);
        assert!(evaluate(evidence).is_none());
        let mut evidence = interval();
        evidence.compared_base = "b".repeat(40);
        assert!(evaluate(evidence).is_none());
        let mut evidence = interval();
        evidence.intervening.push("b".repeat(40));
        assert!(evaluate(evidence).is_none());
        let mut evidence = interval();
        evidence.proof_tree.clear();
        assert!(evaluate(evidence).is_none());
        let mut evidence = interval();
        evidence
            .paths
            .push("swamp/proof/../selection.txt".to_owned());
        assert!(evaluate(evidence).is_none());
    }
}
