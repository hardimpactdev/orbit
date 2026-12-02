//! Reduce a captured Proof Command report against the shard's admitted assignments.

use super::proof_verify_report::{
    case_row, decode_line, evaluate_stdio, is_agent, reset_row, trim_php,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::process::ExitCode;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: u64,
    parent: u64,
    run: String,
    assignments: Vec<Assignment>,
    report_base64: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    command: String,
    file: String,
    batch: String,
    #[serde(default)]
    cases: Vec<String>,
}

fn missing(group: &Assignment, id: &str) -> Value {
    let program = if id.is_empty() {
        group.file.clone()
    } else {
        format!("{}#{id}", group.file)
    };
    let mut row = json!({
        "program": program, "command": group.command, "case": id, "verdict": "unrun", "seconds": 0,
        "cause": "infrastructure", "failed": ["The selected case has no verdict."],
    });
    if id.is_empty() {
        row.as_object_mut()
            .expect("missing row is an object")
            .shift_remove("case");
    }
    row
}

fn reduce(assignments: Vec<Assignment>, report: &[u8]) -> Value {
    let mut reports = HashMap::<&[u8], Vec<&[u8]>>::new();
    let mut invalid = false;
    for line in trim_php(report).split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(payload) = line.splitn(4, |byte| *byte == b'\t').nth(3) else {
            invalid = true;
            continue;
        };
        let key = &line[..line.len() - payload.len() - 1];
        reports.entry(key).or_default().push(payload);
    }

    // The mutating and read-only portions of a batch share a report key.
    let mut groups = Vec::<(String, Assignment)>::new();
    let mut positions = HashMap::<String, usize>::new();
    for mut assignment in assignments {
        let key = format!(
            "{}\t{}\t{}",
            assignment.command, assignment.file, assignment.batch
        );
        if let Some(&position) = positions.get(&key) {
            groups[position].1.cases.append(&mut assignment.cases);
        } else {
            positions.insert(key.clone(), groups.len());
            groups.push((key, assignment));
        }
    }

    let mut cases = Vec::new();
    let mut ran = false;
    for (key, group) in &groups {
        let expected: HashSet<_> = group.cases.iter().map(String::as_str).collect();
        let mut seen = HashSet::new();
        for raw in reports.remove(key.as_bytes()).unwrap_or_default() {
            let Some(line) = decode_line(raw) else {
                invalid = true;
                continue;
            };
            let Some(row) = case_row(&line, &group.command, &group.file) else {
                invalid |= reset_row(&line).is_none() && !is_agent(&line);
                continue;
            };
            let id = line["id"].as_str().expect("case row has an id");
            let assigned = expected.is_empty()
                || expected.contains(id)
                || id
                    .strip_suffix("@merge-base")
                    .is_some_and(|base| expected.contains(base));
            invalid |= !seen.insert(id.to_owned()) || !assigned;
            ran |= row["verdict"] != "unrun";
            cases.push(row);
        }
        cases.extend(
            group
                .cases
                .iter()
                .filter(|id| !seen.contains(*id))
                .map(|id| missing(group, id)),
        );
        if seen.is_empty() && expected.is_empty() {
            cases.push(missing(group, ""));
        }
    }
    if invalid || !reports.is_empty() {
        cases.push(json!({
            "program": "proof-report", "command": "", "verdict": "unrun", "seconds": 0,
            "cause": "infrastructure", "failed": ["The report contains malformed, duplicate or unassigned verdicts."],
        }));
    }
    json!({ "ran": ran, "cases": cases })
}

fn evaluate(request: Request) -> Option<Value> {
    if request.operation == 0
        || request.parent == 0
        || request.operation == request.parent
        || request.run.is_empty()
        || request.assignments.is_empty()
    {
        return None;
    }
    let report = STANDARD.decode(request.report_base64).ok()?;
    Some(json!({
        "operation": request.operation,
        "parent": request.parent,
        "run": request.run,
        "report_sha256": hex::encode(Sha256::digest(&report)),
        "verdict": reduce(request.assignments, &report),
    }))
}

pub fn from_stdio() -> ExitCode {
    evaluate_stdio(evaluate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(batch: &str, cases: &[&str]) -> Assignment {
        Assignment {
            command: "node:list".into(),
            file: "swamp/proof/node/list.cases.yaml".into(),
            batch: batch.into(),
            cases: cases.iter().map(|id| (*id).into()).collect(),
        }
    }

    fn line(batch: &str, value: &str) -> String {
        format!("node:list\tswamp/proof/node/list.cases.yaml\t{batch}\t{value}")
    }

    #[test]
    fn groups_assignments_and_keeps_report_order_and_optional_failure_fields() {
        let report = [
            line("two", r#"{"id":"other","verdict":"passed","secs":1}"#),
            line("one", r#"{"batch":"one","agent":null}"#),
            line("one", r#"{"batch":"one","agent":{"version":"conflicting"}}"#),
            line("one", r#"{"batch":"one","reset":{"reset_seconds":2}}"#),
            line("one", r#"{"id":"b","verdict":"failed","secs":1.5,"cause":"assertion","failed":{"z":"first","a":"second","x":1},"calls":[{"run":"node:list","exit":2,"code":"fixture error","stderr":"tail"},{"run":"node:show","exit":1},{"run":"ignored","exit":1.0}]}"#),
            line("one", r#"{"id":"a","verdict":"passed","secs":2,"batch":"one","reset":{"reset_seconds":3}}"#),
        ].join("\n");
        let verdict = reduce(
            vec![
                assignment("one", &["a"]),
                assignment("two", &["other"]),
                assignment("one", &["b", "missing"]),
            ],
            report.as_bytes(),
        );
        assert_eq!(verdict["ran"], true);
        let rows = verdict["cases"].as_array().unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| row["case"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["b", "a", "missing", "other"]
        );
        assert_eq!(rows[0]["seconds"], 1.5);
        assert_eq!(rows[0]["cause"], "assertion");
        assert_eq!(rows[0]["failed"], json!(["first", "second"]));
        assert_eq!(
            rows[0]["calls"],
            json!([
                {"run":"node:list","exit":2,"code":"fixture error","stderr":"tail"},
                {"run":"node:show","exit":1,"code":null,"stderr":""}
            ])
        );
        assert_eq!(
            rows[2]["failed"],
            json!(["The selected case has no verdict."])
        );
    }

    #[test]
    fn marks_bad_coverage_once_and_keeps_duplicate_and_unassigned_rows_in_a_known_batch() {
        let report = [
            line(
                "one",
                r#"{"id":"a@merge-base","verdict":"passed","secs":1}"#,
            ),
            line(
                "one",
                r#"{"id":"a@merge-base","verdict":"passed","secs":1}"#,
            ),
            line("one", r#"{"id":"extra","verdict":"unrun","secs":0}"#),
            line("one", r#"{"batch":"one","agent":null,"id":null}"#),
            line("foreign", r#"{"id":"a","verdict":"passed","secs":1}"#),
            "untagged".into(),
        ]
        .join("\n");
        let mut bytes = report.into_bytes();
        bytes.extend(format!("\n{}", line("one", "")).as_bytes());
        bytes.push(255);
        let verdict = reduce(
            vec![assignment("one", &["a"]), assignment("absent", &[])],
            &bytes,
        );
        let rows = verdict["cases"].as_array().unwrap();
        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0]["case"], "a@merge-base");
        assert_eq!(rows[1], rows[0]);
        assert_eq!(rows[2]["case"], "extra");
        assert_eq!(rows[3]["case"], "a");
        assert_eq!(rows[3]["verdict"], "unrun");
        assert!(rows[4].get("case").is_none());
        assert_eq!(rows[5]["program"], "proof-report");
        let unrun = reduce(vec![assignment("one", &["a"])], b"");
        assert_eq!(unrun["ran"], false);
        assert_eq!(unrun["cases"][0]["case"], "a");
    }

    #[test]
    fn correlates_the_report_receipt_and_does_not_apply_the_standalone_executor_gate() {
        let report = line("one", r#"{"id":"a","verdict":"passed","secs":1}"#);
        let request = Request {
            operation: 9,
            parent: 8,
            run: "fixed-native-run".into(),
            assignments: vec![assignment("one", &["a"])],
            report_base64: STANDARD.encode(&report),
        };
        let receipt = evaluate(request).unwrap();
        assert_eq!(receipt["operation"], 9);
        assert_eq!(receipt["parent"], 8);
        assert_eq!(receipt["run"], "fixed-native-run");
        assert_eq!(
            receipt["report_sha256"],
            hex::encode(Sha256::digest(report))
        );
        assert_eq!(receipt["verdict"]["cases"][0]["verdict"], "passed");
        assert_eq!(receipt["verdict"]["cases"].as_array().unwrap().len(), 1);
    }
}
