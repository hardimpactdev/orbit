use std::collections::BTreeSet;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::engine::{self, StepRow, receipt_bound::Receipt};
use crate::families::{EngineHandler, receipt_plan};

pub(crate) const KIND: &str = "conn.environment_restart";

pub(super) const ENGINE_HANDLER: EngineHandler = EngineHandler {
    supports: |kind| kind == KIND,
    advance: |id, deadline| Box::pin(receipt_plan::advance(id, deadline)),
    on_receipt: |node, line| Box::pin(receipt_plan::on_receipt(node, line)),
};

#[derive(Deserialize)]
struct Facts {
    invocation_id: String,
    main_pid: u32,
    processes: Vec<Process>,
}

#[derive(Deserialize)]
struct Process {
    pid: u32,
    ppid: u32,
    sid: u32,
    tty: String,
    comm: String,
}

fn invocation(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && id.bytes().any(|b| b != b'0')
}

impl Facts {
    fn guard(&self) -> Result<Value, Value> {
        let unreadable = || json!({"answer":"busy","reason":"processes_unreadable"});
        let pids: BTreeSet<_> = self.processes.iter().map(|p| p.pid).collect();
        let main = self.processes.iter().find(|p| p.pid == self.main_pid);
        let Some(main) = main.filter(|_| {
            !pids.contains(&0)
                && pids.len() == self.processes.len()
                && pids.len() <= 256
                && invocation(&self.invocation_id)
        }) else {
            return Err(unreadable());
        };
        let hosts: BTreeSet<_> = self
            .processes
            .iter()
            .filter(|p| {
                main.comm == "conn-server"
                    && p.ppid == main.pid
                    && p.tty == "?"
                    && p.comm == "MainThread"
            })
            .map(|p| p.pid)
            .collect();
        let provider = |p: &Process| {
            (p.ppid == main.pid || hosts.contains(&p.ppid))
                && p.tty == "?"
                && matches!(p.comm.as_str(), "claude" | "codex")
        };
        let sessions: BTreeSet<_> = self
            .processes
            .iter()
            .filter(|p| provider(p) && p.comm == "claude")
            .map(|p| p.pid)
            .collect();
        let (mut terminals, mut commands) = (0, 0);
        for p in self.processes.iter().filter(|p| p.pid != main.pid) {
            let direct = p.ppid == main.pid;
            if p.tty == "?"
                && (provider(p)
                    || (direct
                        && (hosts.contains(&p.pid)
                            || matches!(p.comm.as_str(), "t3-resource-mon" | "git")))
                    || (sessions.contains(&p.sid) && pids.contains(&p.ppid)))
            {
                continue;
            }
            if direct {
                terminals += 1;
            } else {
                commands += 1;
            }
        }
        if terminals + commands > 0 {
            return Err(
                json!({"answer":"busy","reason":"processes","terminals":terminals,"commands":commands}),
            );
        }
        Ok(json!({"expect_invocation":self.invocation_id,"expect_members":pids}))
    }
}

pub(crate) fn guard(steps: &[StepRow]) -> Result<Value, Value> {
    steps
        .iter()
        .find(|step| step.name == "processes" && step.status == "done")
        .and_then(|step| serde_json::from_str::<Facts>(step.output.as_deref()?).ok())
        .ok_or_else(|| json!({"answer":"busy","reason":"processes_unreadable"}))?
        .guard()
}

pub(crate) fn settled(steps: &[StepRow]) -> Option<Value> {
    steps
        .iter()
        .filter(|step| step.status == "done")
        .find_map(|step| {
            let result: Value = serde_json::from_str(step.output.as_deref()?).ok()?;
            matches!(result["answer"].as_str(), Some("busy" | "skipped")).then_some(result)
        })
        .or_else(|| {
            let restart = steps
                .iter()
                .find(|step| step.name == "restart" && step.status == "failed")?;
            matches!(
                restart.error_code.as_deref(),
                Some(
                    "unit.invocation_changed" | "unit.members_changed" | "unit.members_unreadable"
                )
            )
            .then(|| json!({"answer":"busy","reason":"processes_unreadable"}))
        })
}

pub(crate) fn restart_evidence(stdout: &str, expected: &Value) -> bool {
    serde_json::from_str::<Value>(stdout)
        .ok()
        .is_some_and(|result| {
            matches!(result["state"].as_str(), Some("restarted" | "recovered"))
                && result["invocation_id"].as_str().is_some_and(invocation)
                && result["invocation_id"] != *expected
        })
}

pub(crate) async fn read(id: i64, step: &StepRow, spec: &Value) -> Option<Receipt> {
    let get = || {
        engine::request_read(
            id,
            step.node_id,
            &step.name,
            &step.action,
            spec["input"].clone(),
        )
    };
    let done = |value: Value| Some(Receipt::Done(value.to_string()));
    let fail = |code: &str| Some(Receipt::Failed { code: code.into() });
    if step.name == "label" {
        let line = tokio::time::timeout(Duration::from_secs(3), get())
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        let body = line
            .as_ref()
            .and_then(output)
            .and_then(|answer| serde_json::from_str::<Value>(answer["body"].as_str()?).ok());
        if body.as_ref().is_some_and(|data| {
            data["label"].is_string()
                && data["label"] == spec["expect"]["label"]
                && data["environmentId"].is_string()
                && data["environmentId"] == spec["expect"]["environmentId"]
        }) {
            return done(json!({"ready":true}));
        }
        if step.sends < 21 {
            return None;
        }
        return fail(if body.is_some() {
            "conn.t3_label_mismatch"
        } else {
            "conn.t3_unready"
        });
    }
    let line = tokio::time::timeout(Duration::from_secs(4), get())
        .await
        .ok()?
        .ok()??;
    let answer = output(&line);
    match step.name.as_str() {
        "container" => match answer.as_ref().and_then(|value| value["status"].as_str()) {
            Some("Running") => done(Value::Null),
            Some("Frozen") => done(json!({"answer":"skipped","reason":"frozen"})),
            Some(_) => done(json!({"answer":"skipped","reason":"stopped"})),
            None if answer
                .as_ref()
                .is_some_and(|value| value["state"] == "absent") =>
            {
                done(json!({"answer":"skipped","reason":"stopped"}))
            }
            None => fail("conn.t3_restart_failed"),
        },
        "machine-info"
            if answer
                .as_ref()
                .is_some_and(|value| value["sha256"] == spec["expect"]["sha256"]) =>
        {
            done(Value::Null)
        }
        "machine-info" => done(json!({"answer":"skipped","reason":"name_not_written"})),
        "processes" => {
            let facts = answer.and_then(|value| {
                serde_json::from_value::<Facts>(value.clone())
                    .ok()
                    .map(|facts| (value, facts))
            });
            match facts {
                Some((value, facts)) => match facts.guard() {
                    Ok(_) => done(value),
                    Err(result) => done(result),
                },
                None => done(json!({"answer":"busy","reason":"processes_unreadable"})),
            }
        }
        _ => fail("conn.t3_restart_failed"),
    }
}

fn output(line: &Value) -> Option<Value> {
    (line["status"] == "output").then_some(())?;
    serde_json::from_str(line["stdout"].as_str()?).ok()
}

crate::families::local_plan!("conn.environment_restart.r1");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_process_policy_distinguishes_providers_terminals_and_commands() {
        let mut input = json!({"invocation_id":"a".repeat(32),"main_pid":1,"processes":[
            {"pid":1,"ppid":0,"sid":1,"tty":"?","comm":"conn-server"},
            {"pid":2,"ppid":1,"sid":1,"tty":"?","comm":"MainThread"},
            {"pid":3,"ppid":2,"sid":3,"tty":"?","comm":"claude"},
            {"pid":4,"ppid":3,"sid":3,"tty":"?","comm":"bash"}
        ]});
        let classify = |input: &Value| {
            serde_json::from_value::<Facts>(input.clone())
                .unwrap()
                .guard()
        };
        assert_eq!(
            classify(&input).unwrap()["expect_members"],
            json!([1, 2, 3, 4])
        );
        input["processes"][3]["tty"] = json!("pts/0");
        input["processes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"pid":5,"ppid":1,"sid":5,"tty":"pts/1","comm":"bash"}));
        assert_eq!(
            classify(&input).unwrap_err(),
            json!({"answer":"busy","reason":"processes","terminals":1,"commands":1})
        );
        input["main_pid"] = json!(10);
        assert_eq!(
            classify(&input).unwrap_err()["reason"],
            "processes_unreadable"
        );
    }

    #[test]
    fn guard_accepts_recovery_only_with_a_different_real_invocation() {
        let old = json!("a".repeat(32));
        assert!(!restart_evidence(
            &json!({"state":"recovered","invocation_id":old}).to_string(),
            &old
        ));
        assert!(restart_evidence(
            &json!({"state":"recovered","invocation_id":"b".repeat(32)}).to_string(),
            &old
        ));
    }
}

crate::families::engine_handler!(ENGINE_HANDLER);
