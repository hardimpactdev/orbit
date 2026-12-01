//! `incus.volume.snapshot.ensure`: one snapshot of one custom storage volume, or its absence.

use serde::Deserialize;
use serde_json::{json, Value};

use crate::read::encode;
use crate::{connect, input, not_converged, resources, Failure, State};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    pool: String,
    /// Only `custom`. A container, virtual-machine or image volume is another resource.
    #[serde(rename = "type")]
    kind: String,
    volume: String,
    name: String,
    state: State,
    timeout_ms: u64,
}

/// Create one custom volume snapshot, or delete that snapshot.
///
/// Present creates it when it is missing and answers 0 when it is already there. Absent deletes only this snapshot.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn volume_snapshot_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
    if input.kind != "custom" {
        return Err(Failure::new("incus.input_invalid", "type is custom"));
    }
    resources(&[&input.project, &input.pool, &input.volume, &input.name])?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let path = format!(
        "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}?project={}",
        encode(&input.pool),
        encode(&input.volume),
        encode(&input.name),
        encode(&input.project)
    );
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, &input, found),
        State::Present => apply(&client, &path, &input, found),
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
    if let Some((snapshot, _)) = found {
        owned(&snapshot, &input.name)?;
        return Ok(0);
    }
    client.change(
        "POST",
        &format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/snapshots?project={}",
            encode(&input.pool),
            encode(&input.volume),
            encode(&input.project)
        ),
        Some(&json!({ "name": input.name })),
        None,
    )?;
    match client.get(path)? {
        Some((snapshot, _)) if owned(&snapshot, &input.name).is_ok() => Ok(1),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    const NAME: &str = "2026-11-28T13:00:00Z";

    fn order(socket: &str, state: &str) -> Value {
        json!({
            "socket": socket,
            "project": "default",
            "pool": "default",
            "type": "custom",
            "volume": "spare",
            "name": NAME,
            "state": state,
            "timeout_ms": 5000
        })
    }

    fn path() -> String {
        format!(
            "/1.0/storage-pools/default/volumes/custom/spare/snapshots/{}?project=default",
            encode(NAME)
        )
    }

    #[test]
    fn a_missing_snapshot_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = order(&fake.socket(), "present");
        assert_eq!(volume_snapshot_ensure(&body).expect("create"), 1);
        assert_eq!(volume_snapshot_ensure(&body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        assert_eq!(fake.doc(&path()).expect("stored")["name"], NAME);
    }

    #[test]
    fn an_existing_snapshot_changes_nothing_and_another_stays() {
        let fake = Fake::new();
        fake.insert(&path(), json!({ "name": NAME }));
        let other = format!(
            "/1.0/storage-pools/default/volumes/custom/spare/snapshots/{}?project=default",
            encode("keep")
        );
        fake.insert(&other, json!({ "name": "keep" }));
        let container =
            "/1.0/storage-pools/default/volumes/container/spare/snapshots/keep?project=default";
        fake.insert(container, json!({ "name": "keep" }));
        assert_eq!(
            volume_snapshot_ensure(&order(&fake.socket(), "present")).expect("same"),
            0
        );
        assert_eq!(
            volume_snapshot_ensure(&order(&fake.socket(), "present")).expect("again"),
            0
        );
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "GET"]);
        assert_eq!(fake.doc(&other).expect("other")["name"], "keep");
        assert_eq!(fake.doc(container).expect("container")["name"], "keep");
    }

    #[test]
    fn absence_deletes_only_that_snapshot_and_another_type_writes_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert(&path(), json!({ "name": NAME }));
        let other = format!(
            "/1.0/storage-pools/default/volumes/custom/spare/snapshots/{}?project=default",
            encode("keep")
        );
        fake.insert(&other, json!({ "name": "keep" }));
        assert_eq!(
            volume_snapshot_ensure(&order(&socket, "absent")).expect("delete"),
            1
        );
        assert_eq!(
            volume_snapshot_ensure(&order(&socket, "absent")).expect("again"),
            0
        );
        assert!(fake.doc(&path()).is_none());
        assert_eq!(fake.doc(&other).expect("other")["name"], "keep");
        let calls = fake.calls().len();
        let mut wrong = order(&socket, "present");
        wrong["type"] = json!("container");
        assert_eq!(
            volume_snapshot_ensure(&wrong).expect_err("type").code,
            "incus.input_invalid"
        );
        fake.insert(&path(), json!({ "name": "other" }));
        assert_eq!(
            volume_snapshot_ensure(&order(&socket, "present"))
                .expect_err("name")
                .code,
            "incus.api_failed"
        );
        assert_eq!(fake.doc(&path()).expect("untouched")["name"], "other");
        assert_eq!(fake.calls().len(), calls + 1);
    }
}
