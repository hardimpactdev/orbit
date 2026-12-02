//! Create, delete or rename one snapshot of one custom storage volume.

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
/// Present creates it when it is missing. A snapshot row already listed is converged only when no create of it is still
/// running, or that create has succeeded and the read-back still names it. Absent deletes only this snapshot. A project
/// that does not own its storage is refused before either lookup.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.project_missing`, `incus.project_storage_not_owned`, `incus.operation_timeout`,
/// `incus.api_failed` or `incus.not_converged`.
pub fn volume_snapshot_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
    if input.kind != "custom" {
        return Err(Failure::new("incus.input_invalid", "type is custom"));
    }
    resources(&[&input.project, &input.pool, &input.volume, &input.name])?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    // Before any snapshot read or write: a project without its own volumes resolves them, and their snapshots, to `default`.
    crate::volume::owns_storage(&client, &input.project)?;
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    socket: Option<String>,
    project: String,
    pool: String,
    volume: String,
    from: String,
    to: String,
    created_at: String,
    timeout_ms: u64,
}

/// Rename one custom volume snapshot, verifying the creation time before and after the write.
///
/// # Errors
/// Refuses invalid names, a project that does not own its storage, an occupied destination,
/// a changed source, or an unconfirmed Incus write.
pub fn volume_snapshot_rename(raw: &Value) -> Result<u32, Failure> {
    let order: Rename = input(raw)?;
    resources(&[
        &order.project,
        &order.pool,
        &order.volume,
        &order.from,
        &order.to,
    ])?;
    if order.from == order.to || order.created_at.is_empty() || order.created_at.len() > 64 {
        return Err(Failure::new(
            "incus.input_invalid",
            "invalid snapshot rename names or creation time",
        ));
    }

    let client = connect(order.socket.as_deref(), order.timeout_ms, &[])?;
    crate::volume::owns_storage(&client, &order.project)?;
    let path = |name| {
        format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}?project={}",
            encode(&order.pool),
            encode(&order.volume),
            encode(name),
            encode(&order.project),
        )
    };
    let from = path(&order.from);
    let to = path(&order.to);
    let same = |snapshot: &Value, name: &str| {
        owned(snapshot, name).is_ok() && snapshot["created_at"] == order.created_at
    };
    match (client.get(&from)?, client.get(&to)?) {
        (None, Some((snapshot, _))) if same(&snapshot, &order.to) => return Ok(0),
        (Some((snapshot, _)), None) if same(&snapshot, &order.from) => {}
        _ => {
            return Err(Failure::new(
                "incus.snapshot_conflict",
                "snapshot identity or destination changed",
            ));
        }
    }
    client.change("POST", &from, Some(&json!({"name": order.to})), None)?;
    if client.get(&from)?.is_none()
        && client
            .get(&to)?
            .is_some_and(|(snapshot, _)| same(&snapshot, &order.to))
    {
        return Ok(1);
    }
    Err(not_converged(&order.to))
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
        // Incus inserts this row before the storage driver runs and removes it if that create fails.
        let pending = running_creates(client, input)?;
        if pending.is_empty() {
            return Ok(0);
        }
        for operation in &pending {
            client.wait(operation)?;
        }
        return match client.get(path)? {
            Some((snapshot, _)) if owned(&snapshot, &input.name).is_ok() => Ok(0),
            _ => Err(not_converged(&input.name)),
        };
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

/// Creates of this snapshot that are still running. Incus names the snapshot on the operation, so another snapshot's create
/// does not count. The description is Incus's `VolumeSnapshotCreate`.
fn running_creates(client: &crate::NodeSystem, input: &Input) -> Result<Vec<String>, Failure> {
    let path = format!(
        "/1.0/operations?project={}&recursion=1",
        encode(&input.project)
    );
    let (operations, _) = client
        .get(&path)?
        .ok_or_else(|| Failure::new("incus.api_failed", "no operations list"))?;
    let mut found = Vec::new();
    for operation in operations["running"].as_array().into_iter().flatten() {
        if operation["description"] != "Creating storage volume snapshot" {
            continue;
        }
        let matches = operation["resources"]["storage_volume_snapshots"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|url| url.as_str().is_some_and(|url| names_this(url, input)));
        if !matches {
            continue;
        }
        let id = operation["id"]
            .as_str()
            .filter(|id| crate::NAME.is_match(id))
            .ok_or_else(|| Failure::new("incus.api_failed", "an operation without an id"))?;
        found.push(format!("/1.0/operations/{id}"));
    }
    Ok(found)
}

/// Whether one operation resource URL is this snapshot. Incus path-escapes the URL and omits `project` for `default`.
fn names_this(url: &str, input: &Input) -> bool {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let project = query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key == "project").then_some(value)
    });
    let project_ok = match project {
        Some(value) => crate::list::decode(value).as_deref() == Some(input.project.as_str()),
        None => input.project == "default",
    };
    if !project_ok {
        return false;
    }
    let expected = format!(
        "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}",
        input.pool, input.volume, input.name
    );
    crate::list::decode(path).as_deref() == Some(expected.as_str())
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

    /// The default project owns its volumes, and no snapshot create is running.
    fn prepared(fake: &Fake) {
        fake.insert(
            "/1.0/projects/default",
            json!({"name": "default", "config": {"features.storage.volumes": "true"}}),
        );
        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": []}),
        );
    }

    fn rename_order(fake: &Fake) -> Value {
        json!({
            "socket": fake.socket(),
            "project": "default",
            "pool": "default",
            "volume": "spare",
            "from": NAME,
            "to": "base",
            "created_at": "2026-11-28T13:00:00Z",
            "timeout_ms": 5000,
        })
    }

    const BASE: &str =
        "/1.0/storage-pools/default/volumes/custom/spare/snapshots/base?project=default";

    #[test]
    fn rename_preserves_creation_time_and_can_be_repeated() {
        let fake = Fake::new();
        prepared(&fake);
        fake.insert(&path(), json!({"name": NAME, "created_at": NAME}));
        let order = rename_order(&fake);

        assert_eq!(volume_snapshot_rename(&order), Ok(1));
        assert_eq!(volume_snapshot_rename(&order), Ok(0));
        assert!(fake.doc(&path()).is_none());
        assert_eq!(
            fake.doc(BASE),
            Some(json!({"name": "base", "created_at": NAME}))
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "POST")
                .count(),
            1
        );
    }

    #[test]
    fn rename_refuses_a_changed_source_or_an_occupied_destination() {
        let fake = Fake::new();
        prepared(&fake);
        let order = rename_order(&fake);
        fake.insert(&path(), json!({"name": NAME, "created_at": "changed"}));
        assert_eq!(
            volume_snapshot_rename(&order).unwrap_err().code,
            "incus.snapshot_conflict"
        );

        fake.insert(&path(), json!({"name": NAME, "created_at": NAME}));
        fake.insert(BASE, json!({"name": "base", "created_at": NAME}));
        assert_eq!(
            volume_snapshot_rename(&order).unwrap_err().code,
            "incus.snapshot_conflict"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn a_missing_snapshot_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        prepared(&fake);
        let body = order(&fake.socket(), "present");
        assert_eq!(volume_snapshot_ensure(&body).expect("create"), 1);
        assert_eq!(volume_snapshot_ensure(&body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "GET", "POST", "GET", "GET", "GET", "GET"]);
        assert_eq!(fake.calls()[0].target, "/1.0/projects/default");
        assert_eq!(fake.doc(&path()).expect("stored")["name"], NAME);
    }

    #[test]
    fn an_existing_snapshot_changes_nothing_and_another_stays() {
        let fake = Fake::new();
        prepared(&fake);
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
        assert_eq!(methods, ["GET", "GET", "GET", "GET", "GET", "GET"]);
        assert_eq!(fake.doc(&other).expect("other")["name"], "keep");
        assert_eq!(fake.doc(container).expect("container")["name"], "keep");
    }

    #[test]
    fn absence_deletes_only_that_snapshot_and_another_type_writes_nothing() {
        let fake = Fake::new();
        prepared(&fake);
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
        assert_eq!(fake.calls().len(), calls + 2);
    }

    #[test]
    fn a_project_without_its_own_volumes_is_refused_before_the_snapshot() {
        let fake = Fake::new();
        let project = "p#1:a";
        let project_path = format!("/1.0/projects/{}", encode(project));
        fake.insert(
            &project_path,
            json!({"name": project, "config": {"features.storage.volumes": "false"}}),
        );
        let snapshot = format!(
            "/1.0/storage-pools/default/volumes/custom/spare/snapshots/{}?project={}",
            encode(NAME),
            encode(project)
        );
        fake.insert(&snapshot, json!({ "name": NAME }));
        for state in ["absent", "present"] {
            let mut body = order(&fake.socket(), state);
            body["project"] = json!(project);
            let error = volume_snapshot_ensure(&body).expect_err(state);
            assert_eq!(error.code, "incus.project_storage_not_owned", "{state}");
        }
        assert_eq!(fake.doc(&snapshot).expect("kept")["name"], NAME);
        let calls = fake.calls();
        assert_eq!(calls.len(), 2);
        assert!(calls
            .iter()
            .all(|call| call.method == "GET" && call.target == project_path));
    }
}
