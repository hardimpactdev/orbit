//! `incus.snapshot.ensure`: one snapshot of one instance, or its absence.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::read::encode;
use crate::{connect, input, not_converged, resource, Failure, State};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    instance: String,
    name: String,
    state: State,
    timeout_ms: u64,
    /// Present only. Whether the snapshot keeps the instance's running state.
    #[serde(default)]
    stateful: Option<bool>,
}

/// Create one instance snapshot, or delete that snapshot.
///
/// Present creates it when it is missing. An existing snapshot whose `stateful` flag differs fails before a write. Absent
/// deletes only this snapshot. A repeat answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.snapshot_conflict`, `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn snapshot_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
    if !resource(&input.name) || !stateful_ok(&input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "the snapshot name is not one path part, or stateful does not match the state",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.instance],
    )?;
    let path = format!(
        "/1.0/instances/{}/snapshots/{}?project={}",
        input.instance,
        encode(&input.name),
        input.project
    );
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, &input, found),
        State::Present => apply(&client, &path, &input, found),
    }
}

fn stateful_ok(input: &Input) -> bool {
    match input.state {
        State::Present => input.stateful.is_some(),
        State::Absent => input.stateful.is_none(),
    }
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    input: &Input,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((snapshot, _)) = found else {
        return Ok(0);
    };
    owned(&snapshot, &input.name)?;
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(&input.name)),
    }
}

fn apply(
    client: &crate::NodeSystem,
    path: &str,
    input: &Input,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let stateful = input.stateful.expect("present carries stateful");
    let change = match found {
        None => client.change(
            "POST",
            &format!(
                "/1.0/instances/{}/snapshots?project={}",
                input.instance, input.project
            ),
            Some(&json!({ "name": input.name, "stateful": stateful })),
            None,
        ),
        Some((snapshot, _)) => {
            owned(&snapshot, &input.name)?;
            if flag(&snapshot)? != stateful {
                return Err(Failure::new(
                    "incus.snapshot_conflict",
                    "the snapshot's stateful flag differs",
                ));
            }
            return Ok(0);
        }
    };
    change?;
    match client.get(path)? {
        Some((snapshot, _))
            if owned(&snapshot, &input.name).is_ok() && flag(&snapshot)? == stateful =>
        {
            Ok(1)
        }
        _ => Err(not_converged(&input.name)),
    }
}

fn owned(snapshot: &Value, name: &str) -> Result<(), Failure> {
    if snapshot.get("name").and_then(Value::as_str) == Some(name) {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.api_failed",
            "the snapshot answer names another snapshot",
        ))
    }
}

fn flag(snapshot: &Value) -> Result<bool, Failure> {
    match snapshot.get("stateful") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(Failure::new("incus.api_failed", "stateful is not a bool")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    const NAME: &str = "2026-11-28T13:00:00Z";

    fn order(socket: &str, state: &str, stateful: Option<bool>) -> Value {
        let mut body = json!({
            "socket": socket,
            "project": "default",
            "instance": "app",
            "name": NAME,
            "state": state,
            "timeout_ms": 5000
        });
        if let Some(stateful) = stateful {
            body["stateful"] = json!(stateful);
        }
        body
    }

    fn path() -> String {
        format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(NAME)
        )
    }

    #[test]
    fn a_missing_snapshot_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = order(&fake.socket(), "present", Some(false));
        assert_eq!(snapshot_ensure(&body).expect("create"), 1);
        assert_eq!(snapshot_ensure(&body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        assert_eq!(fake.doc(&path()).expect("stored")["stateful"], false);
    }

    #[test]
    fn a_different_stateful_flag_is_refused_and_another_snapshot_stays() {
        let fake = Fake::new();
        fake.insert(&path(), json!({ "name": NAME, "stateful": true }));
        let other = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode("keep")
        );
        fake.insert(&other, json!({ "name": "keep", "stateful": false }));
        let error =
            snapshot_ensure(&order(&fake.socket(), "present", Some(false))).expect_err("conflict");
        assert_eq!(error.code, "incus.snapshot_conflict");
        assert_eq!(fake.doc(&path()).expect("same")["stateful"], true);
        assert_eq!(fake.doc(&other).expect("other")["name"], "keep");
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn absence_deletes_only_that_snapshot_and_a_bad_name_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(&path(), json!({ "name": NAME, "stateful": false }));
        let other = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode("keep")
        );
        fake.insert(&other, json!({ "name": "keep" }));
        assert_eq!(
            snapshot_ensure(&order(&socket, "absent", None)).expect("delete"),
            1
        );
        assert_eq!(
            snapshot_ensure(&order(&socket, "absent", None)).expect("again"),
            0
        );
        assert!(fake.doc(&path()).is_none());
        assert_eq!(fake.doc(&other).expect("other")["name"], "keep");
        let calls = fake.calls().len();
        let bad = json!({
            "socket": socket, "project": "default", "instance": "app", "name": "../snap",
            "state": "present", "stateful": false, "timeout_ms": 5000
        });
        assert_eq!(
            snapshot_ensure(&bad).expect_err("name").code,
            "incus.input_invalid"
        );
        let wrong = json!({
            "socket": socket, "project": "default", "instance": "app", "name": "snap",
            "state": "absent", "stateful": true, "timeout_ms": 5000
        });
        assert_eq!(
            snapshot_ensure(&wrong).expect_err("flag").code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls().len(), calls);
    }
}
