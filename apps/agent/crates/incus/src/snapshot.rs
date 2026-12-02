//! `incus.snapshot.ensure`: one snapshot of one instance, or its absence.

use serde::Deserialize;
use serde_json::{Value, json};

use crate::read::encode;
use crate::{Failure, NAME, State, connect, input, not_converged, resource};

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
    /// Absent only. The creation time observed for the snapshot that may be deleted.
    #[serde(default)]
    created_at: Option<String>,
}

/// Create one instance snapshot, or delete that snapshot.
///
/// Present creates it when it is missing. An existing snapshot whose `stateful` flag differs fails before a write.
/// A matching record is accepted only after an in-flight create of that snapshot has finished and the record remains.
/// A resource URL names the snapshot in its path segment, percent-decoded once. A GET name is that decoded name.
/// Absent deletes only this snapshot and can require its observed creation time. A parent with an effective dependent disk is refused before either change.
/// A repeat answers 0.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.instance_missing`, `incus.device_dependent`, `incus.snapshot_conflict`,
/// `incus.operation_timeout`, `incus.api_failed` or `incus.not_converged`.
pub fn snapshot_ensure(raw: &Value) -> Result<u32, Failure> {
    let input: Input = input(raw)?;
    if !resource(&input.name) || !options_ok(&input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "the snapshot name or state-specific options are invalid",
        ));
    }
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.instance],
    )?;
    // Incus unescapes this segment twice (the router, then `QueryUnescape`), so one encoding of a literal `%` is a
    // different name. `release%candidate1` goes as `release%2525candidate1`.
    let path = snapshot_path(&input);
    let found = client.get(&path)?;
    match input.state {
        State::Absent => remove(&client, &path, &input, found),
        State::Present => apply(&client, &path, &input, found),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    #[serde(default)]
    socket: Option<String>,
    project: String,
    instance: String,
    from: String,
    to: String,
    created_at: String,
    timeout_ms: u64,
}

/// Rename one snapshot within its instance. The caller supplies the creation time from its read.
/// Refuse an occupied destination and an expanded dependent disk before writing. When a retry finds
/// the source gone and the original snapshot at the destination, report zero changes.
///
/// # Errors
///
/// Refuses invalid names, a conflicting source or destination, dependent disks, and failed or
/// unconfirmed Incus changes.
pub fn snapshot_rename(raw: &Value) -> Result<u32, Failure> {
    let order: Rename = input(raw)?;
    if !resource(&order.from)
        || !resource(&order.to)
        || order.from == order.to
        || !valid_creation_time(&order.created_at)
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "invalid snapshot rename names or creation time",
        ));
    }
    let client = connect(
        order.socket.as_deref(),
        order.timeout_ms,
        &[&order.project, &order.instance],
    )?;
    let from = named_path(&order.project, &order.instance, &order.from);
    let to = named_path(&order.project, &order.instance, &order.to);
    let source = client.get(&from)?;
    let destination = client.get(&to)?;
    let same = |snapshot: &Value, name: &str| {
        owned(snapshot, name).is_ok() && snapshot["created_at"] == order.created_at
    };
    match (source, destination) {
        (None, Some((snapshot, _))) if same(&snapshot, &order.to) => return Ok(0),
        (Some((snapshot, _)), None) if same(&snapshot, &order.from) => {}
        _ => {
            return Err(Failure::new(
                "incus.snapshot_conflict",
                "snapshot identity or destination changed",
            ));
        }
    }
    refuse_dependent(&client, &order.project, &order.instance)?;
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

fn valid_creation_time(value: &str) -> bool {
    !value.is_empty() && value.len() <= 64
}

fn options_ok(input: &Input) -> bool {
    match input.state {
        State::Present => input.stateful.is_some() && input.created_at.is_none(),
        State::Absent => {
            input.stateful.is_none() && input.created_at.as_deref().is_none_or(valid_creation_time)
        }
    }
}

fn snapshot_path(input: &Input) -> String {
    named_path(&input.project, &input.instance, &input.name)
}

fn named_path(project: &str, instance: &str, name: &str) -> String {
    format!(
        "/1.0/instances/{instance}/snapshots/{}?project={project}",
        encode(&encode(name))
    )
}

fn collection(input: &Input) -> String {
    format!(
        "/1.0/instances/{}/snapshots?project={}",
        input.instance, input.project
    )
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
    // A delete of this snapshot also deletes the matching snapshot of each effective dependent disk.
    refuse_dependent(client, &input.project, &input.instance)?;
    if let Some(expected) = &input.created_at {
        let Some((current, _)) = client.get(path)? else {
            return Ok(0);
        };
        owned(&current, &input.name)?;
        if current["created_at"] != *expected {
            return Err(Failure::new(
                "incus.snapshot_conflict",
                "the snapshot creation time changed",
            ));
        }
    }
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
    if let Some((snapshot, _)) = found {
        owned(&snapshot, &input.name)?;
        if flag(&snapshot)? != stateful {
            return Err(Failure::new(
                "incus.snapshot_conflict",
                "the snapshot's stateful flag differs",
            ));
        }
        // Incus writes the snapshot record before the storage operation and removes it if that fails. A matching GET
        // during that window is not the snapshot converged.
        settle_create(client, input)?;
        if let Some((snapshot, _)) = client.get(path)? {
            owned(&snapshot, &input.name)?;
            return if flag(&snapshot)? == stateful {
                Ok(0)
            } else {
                Err(Failure::new(
                    "incus.snapshot_conflict",
                    "the snapshot's stateful flag differs",
                ))
            };
        }
    }
    // A create of this snapshot also creates a snapshot of each effective dependent disk.
    refuse_dependent(client, &input.project, &input.instance)?;
    client.change(
        "POST",
        &collection(input),
        Some(&json!({ "name": input.name, "stateful": stateful })),
        None,
    )?;
    match client.get(path)? {
        Some((snapshot, _))
            if owned(&snapshot, &input.name).is_ok() && flag(&snapshot)? == stateful =>
        {
            Ok(1)
        }
        _ => Err(not_converged(&input.name)),
    }
}

/// Waits for each running create of this snapshot. A failed operation is not a converged snapshot.
fn settle_create(client: &crate::NodeSystem, input: &Input) -> Result<(), Failure> {
    let path = format!("/1.0/operations?project={}&recursion=1", input.project);
    let (operations, _) = client
        .get(&path)?
        .ok_or_else(|| Failure::new("incus.api_failed", "no operations list"))?;
    let running = match operations.get("running") {
        None | Some(Value::Null) => return Ok(()),
        Some(Value::Array(running)) => running,
        Some(_) => {
            return Err(Failure::new(
                "incus.api_failed",
                "operations running is not a list",
            ));
        }
    };
    for operation in running {
        if !creates_this(operation, &input.instance, &input.name) {
            continue;
        }
        let id = operation
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| NAME.is_match(id))
            .ok_or_else(|| {
                Failure::new("incus.api_failed", "a snapshot create has no operation id")
            })?;
        client.wait(&format!("/1.0/operations/{id}"))?;
    }
    Ok(())
}

/// Whether `operation` is Incus's `Snapshotting instance` for this snapshot.
///
/// The snapshot a resource URL names is the path segment after `/1.0/instances/<instance>/snapshots/`, percent-decoded
/// once. Only that decoded name is compared with the order.
fn creates_this(operation: &Value, instance: &str, name: &str) -> bool {
    operation.get("description").and_then(Value::as_str) == Some("Snapshotting instance")
        && operation
            .pointer("/resources/instances_snapshots")
            .and_then(Value::as_array)
            .is_some_and(|urls| {
                urls.iter()
                    .any(|url| snapshot_resource(url, instance, name))
            })
}

fn snapshot_resource(url: &Value, instance: &str, name: &str) -> bool {
    let Some(url) = url.as_str() else {
        return false;
    };
    let path = url.split_once('?').map_or(url, |(path, _)| path);
    let prefix = format!("/1.0/instances/{instance}/snapshots/");
    path.strip_prefix(&prefix)
        .filter(|segment| !segment.is_empty() && !segment.contains('/'))
        .and_then(decode_once)
        .as_deref()
        == Some(name)
}

/// One `PathUnescape` of a path segment. A literal `+` stays. `None` when an escape is broken or the bytes are not UTF-8.
fn decode_once(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))?;
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// Refuses a create or delete that would also change a custom-volume snapshot.
///
/// Incus cascades both to each expanded disk with a pool, a path other than `/`, and `dependent` not false or empty.
/// That includes a disk the instance inherits from a profile, which is absent from its own devices.
fn refuse_dependent(
    client: &crate::NodeSystem,
    project: &str,
    instance_name: &str,
) -> Result<(), Failure> {
    let path = format!("/1.0/instances/{}?project={}", instance_name, project);
    let Some((instance, _)) = client.get(&path)? else {
        return Err(Failure::new(
            "incus.instance_missing",
            format!("{} in {}", instance_name, project),
        ));
    };
    if instance.get("name").and_then(Value::as_str) != Some(instance_name) {
        return Err(Failure::new(
            "incus.api_failed",
            "the instance answer names another instance",
        ));
    }
    let devices = instance
        .get("expanded_devices")
        .ok_or_else(|| Failure::new("incus.api_failed", "the instance has no expanded devices"))?;
    let devices = devices
        .as_object()
        .ok_or_else(|| Failure::new("incus.api_failed", "expanded devices are not an object"))?;
    if dependent_disk(devices)? {
        return Err(Failure::new(
            "incus.device_dependent",
            "an expanded disk is dependent, so this snapshot would change its volume",
        ));
    }
    Ok(())
}

/// Whether any expanded device is a dependent custom volume, as `ForEachDependentDiskType` selects them.
fn dependent_disk(devices: &serde_json::Map<String, Value>) -> Result<bool, Failure> {
    for device in devices.values() {
        let device = device.as_object().ok_or_else(|| {
            Failure::new("incus.api_failed", "an expanded device is not an object")
        })?;
        let field = |key: &str| -> Result<Option<&str>, Failure> {
            match device.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(value)) => Ok(Some(value)),
                Some(_) => Err(Failure::new(
                    "incus.api_failed",
                    "an expanded device field is not a string",
                )),
            }
        };
        let kind = field("type")?;
        let pool = field("pool")?;
        let mount = field("path")?;
        let dependent = field("dependent")?;
        if kind == Some("disk")
            && pool.is_some_and(|pool| !pool.is_empty())
            && mount != Some("/")
            && dependent.is_some_and(|value| !false_or_empty(value))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Incus reads an empty value, or `false`, `0`, `no` or `off`, as not dependent.
fn false_or_empty(value: &str) -> bool {
    value.is_empty()
        || matches!(
            value.to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        )
}

/// The GET `name` is the snapshot Incus already returned. That field is compared as written.
fn owned(snapshot: &Value, name: &str) -> Result<(), Failure> {
    match snapshot.get("name").and_then(Value::as_str) {
        Some(returned) if returned == name => Ok(()),
        _ => Err(Failure::new(
            "incus.api_failed",
            "the snapshot answer names another snapshot",
        )),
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
            encode(&encode(NAME))
        )
    }

    fn parent(fake: &Fake, expanded: &Value) {
        fake.insert(
            "/1.0/instances/app?project=default",
            json!({
                "name": "app",
                "devices": {"root": {"type": "disk", "path": "/", "pool": "default"}},
                "expanded_devices": expanded
            }),
        );
    }

    fn root_disk() -> Value {
        json!({"root": {"type": "disk", "path": "/", "pool": "default"}})
    }

    fn quiet(fake: &Fake) {
        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": []}),
        );
    }

    #[test]
    fn remove_refuses_a_replacement_and_allows_replay_after_matching_absence() {
        let fake = Fake::new();
        parent(&fake, &root_disk());
        let mut body = order(&fake.socket(), "absent", None);
        body["created_at"] = json!("2026-11-28T13:00:00Z");
        fake.insert(&path(), json!({"name": NAME, "created_at": "later"}));
        assert_eq!(
            snapshot_ensure(&body).unwrap_err().code,
            "incus.snapshot_conflict"
        );

        fake.insert(
            &path(),
            json!({"name": NAME, "created_at": body["created_at"]}),
        );
        assert_eq!(snapshot_ensure(&body).unwrap(), 1);
        assert_eq!(snapshot_ensure(&body).unwrap(), 0);

        body["state"] = json!("present");
        body["stateful"] = json!(false);
        assert_eq!(
            snapshot_ensure(&body).unwrap_err().code,
            "incus.input_invalid"
        );
    }

    #[test]
    fn rename_moves_only_the_expected_snapshot_and_repeats_read_only() {
        let fake = Fake::new();
        parent(&fake, &root_disk());
        let created_at = "2026-11-28T13:00:00Z";
        fake.insert(&path(), json!({"name": NAME, "created_at": created_at}));
        let body = json!({
            "socket": fake.socket(), "project": "default", "instance": "app",
            "from": NAME, "to": "seed%next", "created_at": created_at, "timeout_ms": 5000
        });
        let destination = named_path("default", "app", "seed%next");
        fake.insert(
            &destination,
            json!({"name": "seed%next", "created_at": "other"}),
        );
        assert_eq!(
            snapshot_rename(&body).expect_err("occupied").code,
            "incus.snapshot_conflict"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
        assert_eq!(
            fake.doc(&path()).expect("source remains")["created_at"],
            created_at
        );

        let mut open = body;
        open["to"] = json!("seed%new");
        let open_destination = named_path("default", "app", "seed%new");
        assert_eq!(snapshot_rename(&open).expect("rename"), 1);
        assert!(fake.doc(&path()).is_none());
        assert_eq!(
            fake.doc(&open_destination).expect("destination")["created_at"],
            created_at
        );
        assert_eq!(snapshot_rename(&open).expect("repeat"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "POST")
                .count(),
            1
        );
    }

    #[test]
    fn rename_refuses_a_moved_source_or_a_dependent_disk_without_writing() {
        let fake = Fake::new();
        parent(
            &fake,
            &json!({
                "root": {"type": "disk", "path": "/", "pool": "default"},
                "data": {"type": "disk", "path": "/data", "pool": "default", "dependent": "true"}
            }),
        );
        let created_at = "2026-11-28T13:00:00Z";
        fake.insert(&path(), json!({"name": NAME, "created_at": created_at}));
        let mut body = json!({
            "socket": fake.socket(), "project": "default", "instance": "app",
            "from": NAME, "to": "seed-next", "created_at": "2026-11-27T13:00:00Z", "timeout_ms": 5000
        });

        assert_eq!(
            snapshot_rename(&body).expect_err("source changed").code,
            "incus.snapshot_conflict"
        );
        body["created_at"] = json!(created_at);
        assert_eq!(
            snapshot_rename(&body).expect_err("dependent disk").code,
            "incus.device_dependent"
        );
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn a_missing_snapshot_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        parent(&fake, &root_disk());
        quiet(&fake);
        let body = order(&fake.socket(), "present", Some(false));
        assert_eq!(snapshot_ensure(&body).expect("create"), 1);
        assert_eq!(snapshot_ensure(&body).expect("again"), 0);
        let calls = fake.calls();
        assert_eq!(calls[0].target, path());
        let methods: Vec<_> = calls.into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "GET", "POST", "GET", "GET", "GET", "GET"]);
        assert_eq!(fake.doc(&path()).expect("stored")["stateful"], false);
        assert_eq!(fake.doc(&path()).expect("stored")["name"], NAME);
    }

    #[test]
    fn a_different_stateful_flag_is_refused_and_another_snapshot_stays() {
        let fake = Fake::new();
        fake.insert(&path(), json!({ "name": NAME, "stateful": true }));
        let other = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode("keep"))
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
        parent(&fake, &root_disk());
        fake.insert(&path(), json!({ "name": NAME, "stateful": false }));
        let other = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode("keep"))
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

    #[test]
    fn a_root_or_non_dependent_disk_still_creates() {
        let fake = Fake::new();
        parent(
            &fake,
            &json!({
                "root": {"type": "disk", "path": "/", "pool": "default", "dependent": "yes"},
                "extra": {"type": "disk", "path": "/extra", "pool": "pool1", "source": "extra", "dependent": "false"}
            }),
        );
        assert_eq!(
            snapshot_ensure(&order(&fake.socket(), "present", Some(false))).expect("create"),
            1
        );
        assert!(fake.calls().iter().any(|call| call.method == "POST"));
    }

    #[test]
    fn an_inherited_dependent_disk_is_refused_before_create_or_delete() {
        let fake = Fake::new();
        let socket = fake.socket();
        // `data` is only on the expanded devices: the instance inherits it from a profile.
        parent(
            &fake,
            &json!({
                "root": {"type": "disk", "path": "/", "pool": "default", "dependent": "true"},
                "extra": {"type": "disk", "path": "/extra", "pool": "pool1", "source": "extra"},
                "data": {"type": "disk", "path": "/srv", "pool": "pool1", "source": "inner", "dependent": "true"}
            }),
        );
        let error = snapshot_ensure(&order(&socket, "present", Some(false))).expect_err("create");
        assert_eq!(error.code, "incus.device_dependent");
        assert!(fake.doc(&path()).is_none());
        fake.insert(&path(), json!({ "name": NAME, "stateful": false }));
        let error = snapshot_ensure(&order(&socket, "absent", None)).expect_err("delete");
        assert_eq!(error.code, "incus.device_dependent");
        assert_eq!(fake.doc(&path()).expect("kept")["name"], NAME);
        assert!(fake.calls().iter().all(|call| call.method == "GET"));
    }

    #[test]
    fn a_running_create_is_settled_before_it_counts_as_present() {
        let fake = Fake::new();
        fake.insert(&path(), json!({ "name": NAME, "stateful": false }));
        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": [
                {"id": "op9", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/keep"]}},
                {"id": "op1", "description": "Snapshotting instance", "resources": {"instances_snapshots": [format!("/1.0/instances/app/snapshots/{NAME}")]}}
            ]}),
        );
        fake.insert(
            "/1.0/operations/op1/wait",
            json!({"status_code": 200, "status": "Success", "err": ""}),
        );
        assert_eq!(
            snapshot_ensure(&order(&fake.socket(), "present", Some(false))).expect("settled"),
            0
        );
        let targets: Vec<_> = fake
            .calls()
            .iter()
            .map(|call| call.target.clone())
            .collect();
        let wait_at = targets
            .iter()
            .position(|target| target.contains("/wait"))
            .expect("a wait");
        let last_snap = targets
            .iter()
            .rposition(|target| target.contains("/snapshots/"))
            .expect("a read-back");
        assert!(wait_at < last_snap, "{targets:?}");
        assert!(
            targets[wait_at].starts_with("/1.0/operations/op1/wait"),
            "{}",
            targets[wait_at]
        );
        assert!(fake.calls().iter().all(|call| call.method != "POST"));
    }

    #[test]
    fn a_running_create_that_fails_is_not_converged() {
        let fake = Fake::new();
        fake.insert(&path(), json!({ "name": NAME, "stateful": false }));
        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": [
                {"id": "op9", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/keep"]}},
                {"id": "op8", "description": "Deleting snapshot", "resources": {"instances_snapshots": [format!("/1.0/instances/app/snapshots/{NAME}")]}},
                {"id": "op1", "description": "Snapshotting instance", "resources": {"instances_snapshots": [format!("/1.0/instances/app/snapshots/{NAME}")]}}
            ]}),
        );
        fake.insert(
            "/1.0/operations/op1/wait",
            json!({"status_code": 400, "status": "Failure", "err": "snapshot failed"}),
        );
        let error =
            snapshot_ensure(&order(&fake.socket(), "present", Some(false))).expect_err("failed");
        assert_eq!(error.code, "incus.api_failed");
        let waits: Vec<_> = fake
            .calls()
            .iter()
            .filter(|call| call.target.contains("/wait"))
            .map(|call| call.target.clone())
            .collect();
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0].starts_with("/1.0/operations/op1/wait"),
            "{}",
            waits[0]
        );
        assert!(fake.calls().iter().all(|call| call.method != "POST"));
    }

    #[test]
    fn a_percent_in_the_name_is_addressed_twice_and_stored_decoded() {
        let fake = Fake::new();
        parent(&fake, &root_disk());
        quiet(&fake);
        let name = "release%candidate1";
        let mut body = order(&fake.socket(), "present", Some(false));
        body["name"] = json!(name);
        assert_eq!(snapshot_ensure(&body).expect("create"), 1);
        let wire = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode(name))
        );
        let once = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(name)
        );
        assert_eq!(fake.doc(&wire).expect("stored")["name"], name);
        assert!(
            fake.doc(&once).is_none(),
            "a single encoding is a different name"
        );
        let calls = fake.calls();
        let post = calls
            .iter()
            .find(|call| call.method == "POST")
            .expect("create");
        assert_eq!(post.body["name"], name);
        assert!(
            calls
                .iter()
                .any(|call| call.method == "GET" && call.target == wire),
            "{calls:?}"
        );
        assert_eq!(snapshot_ensure(&body).expect("again"), 0);
    }

    #[test]
    fn one_resource_url_names_only_one_snapshot() {
        let segment = "a%2Bb";
        let decoded = "a+b";
        let literal = json!("/1.0/instances/app/snapshots/a%2Bb");
        let encoded = json!(format!("/1.0/instances/app/snapshots/{}", encode(segment)));
        // The old comparison also accepted the raw segment, so this URL matched both names.
        assert!(snapshot_resource(&literal, "app", decoded));
        assert!(!snapshot_resource(&literal, "app", segment));
        assert!(snapshot_resource(&encoded, "app", segment));
        assert!(!snapshot_resource(
            &encoded,
            "app",
            encode(segment).as_str()
        ));
        assert!(snapshot_resource(
            &json!("/1.0/instances/app/snapshots/a+b"),
            "app",
            decoded
        ));
        assert!(!snapshot_resource(
            &json!("/1.0/instances/app/snapshots/a+b"),
            "app",
            "a b"
        ));

        let release = "release%candidate1";
        let raw = json!("/1.0/instances/app/snapshots/release%candidate1");
        let once = json!(format!("/1.0/instances/app/snapshots/{}", encode(release)));
        let twice = json!(format!(
            "/1.0/instances/app/snapshots/{}",
            encode(&encode(release))
        ));
        assert!(!snapshot_resource(&raw, "app", release));
        assert!(snapshot_resource(&once, "app", release));
        assert!(!snapshot_resource(&once, "app", encode(release).as_str()));
        assert!(!snapshot_resource(&twice, "app", release));
        assert!(snapshot_resource(&twice, "app", encode(release).as_str()));
        assert!(!snapshot_resource(
            &json!("/1.0/instances/app/snapshots/release%25other"),
            "app",
            release
        ));

        let fake = Fake::new();
        let wire = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode(segment))
        );
        fake.insert(&wire, json!({ "name": segment, "stateful": false }));
        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": [
                {"id": "op-other", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/a%2Bb"]}}
            ]}),
        );
        fake.insert(
            "/1.0/operations/op-other/wait",
            json!({"status_code": 200, "status": "Success", "err": ""}),
        );
        let mut body = order(&fake.socket(), "present", Some(false));
        body["name"] = json!(segment);
        assert_eq!(snapshot_ensure(&body).expect("present"), 0);
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.method == "GET" && !call.target.contains("/wait")),
            "the URL of {decoded} is not settled: {:?}",
            fake.calls()
        );

        let fake = Fake::new();
        quiet(&fake);
        let plus = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode(decoded))
        );
        fake.insert(&plus, json!({ "name": segment, "stateful": false }));
        let mut body = order(&fake.socket(), "present", Some(false));
        body["name"] = json!(decoded);
        let error = snapshot_ensure(&body).expect_err("another snapshot");
        assert_eq!(error.code, "incus.api_failed");
        assert!(
            error.detail.contains("another snapshot"),
            "{}",
            error.detail
        );
        assert!(
            fake.calls()
                .iter()
                .all(|call| call.target.contains("/snapshots/")),
            "the decoded GET name is not present: {:?}",
            fake.calls()
        );
    }

    #[test]
    fn an_encoded_operation_url_is_this_snapshot_on_settle_and_read_back() {
        let fake = Fake::new();
        parent(&fake, &root_disk());
        let name = "release%candidate1";
        let escaped = "release%25candidate1";
        assert_eq!(encode(name), escaped, "one encoding of a literal percent");
        let mut body = order(&fake.socket(), "present", Some(false));
        body["name"] = json!(name);

        assert_eq!(snapshot_ensure(&body).expect("create"), 1);
        let wire = format!(
            "/1.0/instances/app/snapshots/{}?project=default",
            encode(&encode(name))
        );
        assert_eq!(fake.doc(&wire).expect("stored")["name"], name);
        let post = fake
            .calls()
            .into_iter()
            .find(|call| call.method == "POST")
            .expect("create");
        assert_eq!(post.body["name"], name);
        assert!(
            fake.calls().iter().any(|call| {
                call.method == "GET"
                    && call.target == wire
                    && call.response.get("name").and_then(Value::as_str) == Some(name)
            }),
            "the read-back answered the decoded name"
        );

        fake.insert(
            "/1.0/operations?project=default&recursion=1",
            json!({"running": [
                {"id": "op2", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/release%2525candidate1"]}},
                {"id": "op9", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/release%25other"]}},
                {"id": "op-raw", "description": "Snapshotting instance", "resources": {"instances_snapshots": ["/1.0/instances/app/snapshots/release%candidate1"]}},
                {"id": "op1", "description": "Snapshotting instance", "resources": {"instances_snapshots": [format!("/1.0/instances/app/snapshots/{escaped}?project=default")]}}
            ]}),
        );
        fake.insert(
            "/1.0/operations/op-raw/wait",
            json!({"status_code": 200, "status": "Success", "err": ""}),
        );
        fake.insert(
            "/1.0/operations/op1/wait",
            json!({"status_code": 200, "status": "Success", "err": ""}),
        );

        assert_eq!(snapshot_ensure(&body).expect("settled"), 0);
        let calls = fake.calls();
        let waits: Vec<_> = calls
            .iter()
            .filter(|call| call.target.contains("/wait"))
            .map(|call| call.target.clone())
            .collect();
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0].starts_with("/1.0/operations/op1/wait"),
            "{}",
            waits[0]
        );
        assert_eq!(calls.iter().filter(|call| call.method == "POST").count(), 1);
        let read_back = calls
            .iter()
            .rev()
            .find(|call| call.method == "GET" && call.target == wire)
            .expect("read-back");
        assert_eq!(
            read_back.response.get("name").and_then(Value::as_str),
            Some(name)
        );
    }
}
