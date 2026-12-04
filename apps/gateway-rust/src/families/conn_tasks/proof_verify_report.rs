//! Evaluate the complete native report of a standalone Proof Verify Operation.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::io::{self, Read};
use std::process::ExitCode;

const MAX_REQUEST_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: u64,
    run: String,
    command: String,
    file: String,
    native_status: String,
    native_error_code: Option<String>,
    report_base64: String,
}

pub(super) fn trim_php(mut line: &[u8]) -> &[u8] {
    let whitespace = |byte: &u8| matches!(*byte, b' ' | b'\t' | b'\n' | b'\r' | 0 | 11);
    while line.first().is_some_and(whitespace) {
        line = &line[1..];
    }
    while line.last().is_some_and(whitespace) {
        line = &line[..line.len() - 1];
    }
    line
}

// PHP's default decode limit rejects 512 nested containers. Serde's default is lower.
pub(super) fn decode_line(raw: &[u8]) -> Option<Value> {
    let line = trim_php(raw);
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for &byte in line {
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else {
            match byte {
                b'"' => quoted = true,
                b'[' | b'{' => {
                    depth += 1;
                    if depth == 512 {
                        return None;
                    }
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    let mut decoder = serde_json::Deserializer::from_slice(line);
    decoder.disable_recursion_limit();
    let value = Value::deserialize(&mut decoder).ok()?;
    decoder.end().ok()?;
    Some(value)
}

fn strings(values: Option<&Value>) -> Vec<&str> {
    array_values(values)
        .into_iter()
        .filter_map(Value::as_str)
        .collect()
}

// PHP decodes objects as associative arrays. Keep their source order as well as list order.
fn array_values(value: Option<&Value>) -> Vec<&Value> {
    match value {
        Some(Value::Array(rows)) => rows.iter().collect(),
        Some(Value::Object(rows)) => rows.values().collect(),
        _ => Vec::new(),
    }
}

fn failed_call(call: &Value) -> Option<Value> {
    let run = call["run"].as_str().filter(|run| !run.is_empty())?;
    let exit = call["exit"].as_i64()?;
    Some(json!({
        "run": run,
        "exit": exit,
        "code": call["code"].as_str(),
        "stderr": call["stderr"].as_str().unwrap_or_default(),
    }))
}

pub(super) fn case_row(line: &Value, command: &str, file: &str) -> Option<Value> {
    let id = line["id"].as_str().filter(|id| !id.is_empty())?;
    let verdict = line["verdict"].as_str()?;
    let seconds = &line["secs"];
    if !matches!(verdict, "passed" | "failed" | "unrun") || !seconds.is_number() {
        return None;
    }
    let mut row = json!({
        "program": format!("{file}#{id}"), "command": command, "case": id,
        "verdict": verdict, "seconds": seconds,
    });
    if let Some(cause) = line["cause"].as_str() {
        row["cause"] = json!(cause);
    }
    let failures = strings(line.get("failed"));
    if !failures.is_empty() {
        row["failed"] = json!(failures);
    }
    let calls: Vec<_> = array_values(line.get("calls"))
        .into_iter()
        .filter_map(failed_call)
        .collect();
    if !calls.is_empty() {
        row["calls"] = json!(calls);
    }
    Some(row)
}

pub(super) fn reset_row(line: &Value) -> Option<Value> {
    let batch = line["batch"].as_str().filter(|batch| !batch.is_empty())?;
    let seconds = &line["reset"]["reset_seconds"];
    if !seconds
        .as_f64()
        .is_some_and(|seconds| seconds.is_finite() && seconds >= 0.0)
    {
        return None;
    }
    Some(json!({"batch": batch, "reset_seconds": seconds}))
}

pub(super) fn is_agent(line: &Value) -> bool {
    line["batch"].is_string() && line.get("agent").is_some() && line.get("id").is_none()
}

fn hex_matches(value: &str, length: usize) -> bool {
    // The pinned PHP PCRE uses $, which also matches before a single final LF.
    let hex = value.strip_suffix('\n').unwrap_or(value);
    hex.len() == length
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

fn executor(agent: &Value) -> Option<Value> {
    let commit = agent["commit"]
        .as_str()
        .filter(|commit| hex_matches(commit, 40))?;
    let digest = agent["executor_sha256"]
        .as_str()
        .filter(|digest| hex_matches(digest, 64))?;
    let version = agent["version"]
        .as_str()
        .filter(|version| !version.is_empty())?;
    let source = agent["source"]
        .as_str()
        .filter(|source| matches!(*source, "pin" | "build"))?;
    Some(json!({"commit": commit, "version": version, "source": source, "executor_sha256": digest}))
}

fn evaluate(request: Request) -> Option<Value> {
    let status = request.native_status.as_str();
    if request.operation == 0
        || request.run.is_empty()
        || request.command.is_empty()
        || request.file.is_empty()
        || !matches!(status, "succeeded" | "failed" | "cancelled" | "interrupted")
    {
        return None;
    }
    let report = STANDARD.decode(request.report_base64).ok()?;
    let mut cases = Vec::new();
    let mut batches = Vec::new();
    let mut identity = None;
    let mut unknown = false;
    let mut conflicting = false;
    for raw in report.split(|byte| *byte == b'\n') {
        let Some(line) = decode_line(raw) else {
            continue;
        };
        cases.extend(case_row(&line, &request.command, &request.file));
        batches.extend(reset_row(&line));
        if is_agent(&line) {
            match executor(&line["agent"]) {
                Some(agent) => {
                    let first = identity.get_or_insert_with(|| agent.clone());
                    conflicting |= *first != agent;
                }
                None => unknown = true,
            }
        }
    }
    let executor_error = match (unknown, conflicting, identity.is_some()) {
        (true, _, _) => Some("unknown"),
        (false, true, _) => Some("conflicting"),
        (false, false, false) => Some("absent"),
        _ => None,
    };
    if executor_error.is_some() {
        identity = None;
    }
    if cases.is_empty() {
        cases.push(json!({"program": request.file, "command": request.command, "verdict": "unrun", "seconds": 0}));
    }
    let ran = cases.iter().any(|case| case["verdict"] != "unrun");
    let all_passed = cases.iter().all(|case| case["verdict"] == "passed");
    let (terminal_status, code) = match status {
        "cancelled" | "interrupted" => (status, request.native_error_code.as_deref()),
        "succeeded" if all_passed && executor_error.is_none() => ("succeeded", None),
        _ if !ran => ("failed", Some("proof.run_failed")),
        _ if all_passed && executor_error.is_some() => ("failed", Some("proof.executor_unknown")),
        _ if all_passed => ("failed", Some("proof.restore_failed")),
        _ => ("failed", Some("proof.cases_failed")),
    };
    Some(json!({
        "operation": request.operation,
        "run": request.run,
        "verdict": {
            "status": terminal_status,
            "error_code": code,
            "cases": cases,
            "batches": batches,
            "executor": identity,
            "executor_error": executor_error,
        },
    }))
}

pub fn from_stdio() -> ExitCode {
    evaluate_stdio(evaluate)
}

pub(super) fn evaluate_stdio<T: DeserializeOwned>(
    eval: impl FnOnce(T) -> Option<Value>,
) -> ExitCode {
    let mut input = Vec::new();
    if io::stdin()
        .take(MAX_REQUEST_BYTES + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() as u64 > MAX_REQUEST_BYTES
    {
        return ExitCode::FAILURE;
    }
    let answer = serde_json::from_slice(&input).ok().and_then(eval);
    match answer {
        Some(answer) if serde_json::to_writer(io::stdout().lock(), &answer).is_ok() => {
            ExitCode::SUCCESS
        }
        _ => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(status: &str, lines: &[u8]) -> Value {
        let request = Request {
            operation: 9,
            run: "fixed-native-run".to_owned(),
            command: "node:list".to_owned(),
            file: "swamp/proof/node/list.cases.yaml".to_owned(),
            native_status: status.to_owned(),
            native_error_code: None,
            report_base64: STANDARD.encode(lines),
        };
        evaluate(request).expect("evaluate")["verdict"].clone()
    }

    fn agent(version: &str) -> String {
        json!({"batch": "base", "agent": {"commit":"a".repeat(40), "version": version,
            "source": "build", "executor_sha256": "b".repeat(64)}})
        .to_string()
    }

    #[test]
    fn keeps_case_call_and_reset_order_and_ignores_invalid_lines() {
        let lines = format!(
            "invalid\n{{\"id\":\"z\",\"verdict\":\"passed\",\"secs\":1.5}}\n{{\"batch\":\"base\",\"reset\":{{\"reset_seconds\":0}}}}\n{{\"id\":\"a\",\"verdict\":\"failed\",\"secs\":2,\"cause\":\"assertion\",\"failed\":{{\"z\":\"z\",\"a\":\"a\",\"x\":1}},\"calls\":[{{\"run\":\"list\",\"exit\":1,\"stderr\":\"tail\"}},{{\"run\":\"bad\",\"exit\":1.0}}]}}\n{}",
            agent("1")
        );
        let value = report("succeeded", lines.as_bytes());
        assert_eq!(value["error_code"], "proof.cases_failed");
        assert_eq!(value["cases"][0]["case"], "z");
        assert_eq!(value["cases"][1]["failed"], json!(["z", "a"]));
        assert_eq!(
            value["cases"][1]["calls"],
            json!([{"run":"list","exit":1,"code":null,"stderr":"tail"}])
        );
        assert_eq!(
            value["batches"],
            json!([{"batch":"base","reset_seconds":0}])
        );
    }

    #[test]
    fn maps_native_status_and_executor_precedence() {
        let passed = "{\"id\":\"a\",\"verdict\":\"passed\",\"secs\":0}";
        let unrun = "{\"id\":\"a\",\"verdict\":\"unrun\",\"secs\":0}";
        let with_agent = format!("{passed}\n{}", agent("1"));
        assert_eq!(report("failed", b"\xff")["error_code"], "proof.run_failed");
        assert_eq!(
            report("failed", unrun.as_bytes())["error_code"],
            "proof.run_failed"
        );
        assert_eq!(
            report("succeeded", passed.as_bytes())["executor_error"],
            "absent"
        );
        assert_eq!(
            report("failed", passed.as_bytes())["error_code"],
            "proof.executor_unknown"
        );
        assert_eq!(
            report("failed", with_agent.as_bytes())["error_code"],
            "proof.restore_failed"
        );
        assert_eq!(
            report("succeeded", with_agent.as_bytes())["status"],
            "succeeded"
        );
        let conflict = format!("{with_agent}\n{}", agent("2"));
        assert_eq!(
            report("succeeded", conflict.as_bytes())["executor_error"],
            "conflicting"
        );
        let unknown = format!("{conflict}\n{{\"batch\":\"other\",\"agent\":null}}");
        assert_eq!(
            report("succeeded", unknown.as_bytes())["executor_error"],
            "unknown"
        );
        assert_eq!(
            report("interrupted", unknown.as_bytes())["status"],
            "interrupted"
        );
        assert_eq!(
            report("cancelled", unknown.as_bytes())["error_code"],
            Value::Null
        );
    }

    #[test]
    fn keeps_full_report_and_php_json_depth_boundary() {
        let row = |id: &str, nested: usize| {
            format!(
                "{{\"id\":\"{id}\",\"verdict\":\"passed\",\"secs\":1,\"extra\":{}0{}}}",
                "[".repeat(nested),
                "]".repeat(nested)
            )
        };
        let mut lines = format!(
            "{}\n{}\n{}\n",
            " ".repeat(4400),
            row("valid", 510),
            row("deep", 511)
        )
        .into_bytes();
        lines.push(255);
        lines.extend(format!("\n{}", agent("1")).as_bytes());
        let value = report("succeeded", &lines);
        assert_eq!(value["status"], "succeeded");
        assert_eq!(value["cases"].as_array().expect("cases").len(), 1);
        assert_eq!(value["cases"][0]["case"], "valid");
    }
}
