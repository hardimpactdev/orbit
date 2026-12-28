//! Converge the configuration of one Incus project.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Condvar, Mutex, PoisonError};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{Answer, API_FAILED, TIMEOUT};
use crate::exec::encoded;
use crate::instance::count;
use crate::read::string_map;
use crate::{connect, not_converged, Failure, NAME};

const UNSET_KEY: &str = "restricted.devices.disk.paths";
/// The servers a restricted project's migrations may connect to, comma-separated.
const MIGRATION_SERVERS_KEY: &str = "restricted.migrations.servers";
/// The API extension of an Incus that has [`MIGRATION_SERVERS_KEY`] (7.8). An Incus without it restricts no migration
/// and refuses the key.
const MIGRATION_SERVERS_EXTENSION: &str = "projects_restricted_migrations_servers";

/// Project request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: crate::State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Keys that must be absent. Only `restricted.devices.disk.paths` is admitted.
    #[serde(default)]
    pub unset: Vec<String>,
}

/// Converge selected configuration keys of one project, or remove the project when nothing uses it.
///
/// A present update sends `PUT` with the description from the read and the complete configuration that will be
/// stored: the keys already stored, the order's keys written over them, and each `unset` key removed. A repeat
/// that finds every requested key right changes nothing. An update that another writer overtakes starts again from the
/// project it left. This project's own default profile does not count as a user.
///
/// # Errors
///
/// `incus.input_invalid`, `incus.project_in_use`, `incus.operation_timeout`, `incus.api_failed` or
/// `incus.not_converged`.
pub fn project_ensure(input: &EnsureInput) -> Result<u32, Failure> {
    if !wanted(input) {
        return Err(Failure::new(
            "incus.input_invalid",
            "the configuration is outside the closed list, or unset names another key",
        ));
    }
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[&input.name])?;
    let path = format!("/1.0/projects/{}", input.name);
    let _held = Held::take(&client, &input.name)?;
    let found = client.get(&path)?;
    match input.state {
        crate::State::Absent => remove(&client, &path, input, found),
        crate::State::Present => apply(&client, &path, input, found),
    }
}

fn wanted(input: &EnsureInput) -> bool {
    let unset_ok = input.unset.iter().all(|key| key == UNSET_KEY)
        && !input.unset.iter().any(|key| input.config.contains_key(key));
    match input.state {
        crate::State::Present => {
            unset_ok && input.config.iter().all(|(key, value)| admitted(key, value))
        }
        crate::State::Absent => unset_ok && input.config.is_empty() && input.unset.is_empty(),
    }
}

fn admitted(key: &str, value: &str) -> bool {
    let flag = matches!(value, "true" | "false");
    // Incus 7.0.2 validates each restriction key on its own. `deny` is not a value of any of them.
    match key {
        "features.images"
        | "features.profiles"
        | "features.networks"
        | "features.storage.volumes"
        | "restricted" => flag,
        "restricted.containers.privilege" => matches!(value, "unprivileged" | "isolated" | "allow"),
        "restricted.devices.disk" => matches!(value, "allow" | "block" | "managed"),
        "restricted.containers.interception" => matches!(value, "allow" | "block" | "full"),
        "restricted.devices.proxy"
        | "restricted.snapshots"
        | "restricted.backups"
        | "restricted.containers.nesting"
        | "restricted.containers.lowlevel" => matches!(value, "allow" | "block"),
        "restricted.networks.access" => value.split(',').all(|name| NAME.is_match(name)),
        "limits.virtual-machines" => value == "0" || count(value),
        _ => false,
    }
}

fn remove(
    client: &crate::NodeSystem,
    path: &str,
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    let Some((project, _)) = found else {
        return Ok(0);
    };
    owned(&project, &input.name)?;
    if users(&project, &input.name)? {
        return Err(Failure::new(
            "incus.project_in_use",
            format!("{} is in use", input.name),
        ));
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
    input: &EnsureInput,
    found: Option<(Value, Option<String>)>,
) -> Result<u32, Failure> {
    match found {
        None => client.change(
            "POST",
            "/1.0/projects",
            Some(&json!({ "name": input.name, "config": input.config })),
            None,
        )?,
        Some(found) => {
            let changed = rewrite(client, path, &input.name, found, |config| {
                config.extend(input.config.clone());
                for key in &input.unset {
                    config.remove(key);
                }
            })?;
            if !changed {
                return Ok(0);
            }
        }
    }
    match client.get(path)? {
        Some((project, _)) if holds(&project, input) => Ok(1),
        _ => Err(not_converged(&input.name)),
    }
}

/// Lets migrations of `project` connect to `server`, the `host[:port]` of the operation URL they dial.
///
/// Incus compares each listed server with that authority as a whole, ignoring case. Servers already listed stay.
pub(crate) fn allow_migration_server(
    client: &crate::NodeSystem,
    project: &str,
    server: &str,
) -> Result<(), Failure> {
    let missing = |path: &str| Failure::new(API_FAILED, format!("GET {path}: not found"));
    let (incus, _) = client.get("/1.0")?.ok_or_else(|| missing("/1.0"))?;
    let restricts = incus["api_extensions"]
        .as_array()
        .is_some_and(|all| all.iter().any(|name| name == MIGRATION_SERVERS_EXTENSION));
    if !restricts {
        return Ok(());
    }
    let path = format!("/1.0/projects/{}", encoded(project));
    let _held = Held::take(client, project)?;
    let found = client.get(&path)?.ok_or_else(|| missing(&path))?;
    rewrite(client, &path, project, found, |config| {
        let servers = config.entry(MIGRATION_SERVERS_KEY.to_owned()).or_default();
        let mut listed: Vec<&str> = split_servers(servers).collect();
        if !listed.iter().any(|name| name.eq_ignore_ascii_case(server)) {
            listed.push(server);
            *servers = listed.join(",");
        }
    })
    .map(drop)
}

/// The servers in one [`MIGRATION_SERVERS_KEY`] value, as Incus splits it.
pub(crate) fn split_servers(servers: &str) -> impl Iterator<Item = &str> {
    servers
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// The projects this process changes now.
static HELD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
static FREED: Condvar = Condvar::new();

/// The hold on one project from the read of its configuration to the end of the write; dropping it lets the next change
/// of that project start.
///
/// The `ETag` alone does not keep two writers apart: Incus checks it in one transaction and stores the new configuration
/// in another, so two writes of one version can both succeed and the later one drops the keys of the first.
#[must_use = "the project is free again as soon as the hold drops"]
struct Held<'a>(&'a str);

impl<'a> Held<'a> {
    /// Waits for the project until the client's deadline.
    fn take(client: &crate::NodeSystem, project: &'a str) -> Result<Self, Failure> {
        let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
        while held.contains(project) {
            let left = client.remaining().ok_or_else(|| {
                Failure::new(
                    TIMEOUT,
                    format!("another change of project {project} still runs"),
                )
            })?;
            held = FREED
                .wait_timeout(held, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        held.insert(project.to_owned());
        Ok(Self(project))
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        HELD.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(self.0);
        FREED.notify_all();
    }
}

/// Stores what `edit` makes of a project's complete configuration, and answers whether that changed anything. The caller
/// holds the project ([`Held`]) since before it read `found`.
///
/// Incus persists the map of a `PUT` as it is, so a key left out is deleted: `edit` gets every stored key. The write
/// carries the `ETag` of its read. When a writer outside this process came first (412), `edit` runs again on what that
/// writer stored, until the client's deadline; each round means that some writer succeeded.
fn rewrite(
    client: &crate::NodeSystem,
    path: &str,
    name: &str,
    mut found: (Value, Option<String>),
    edit: impl Fn(&mut BTreeMap<String, String>),
) -> Result<bool, Failure> {
    loop {
        let (project, etag) = found;
        owned(&project, name)?;
        let stored = config_of(&project)?;
        let mut config = stored.clone();
        edit(&mut config);
        if config == stored {
            return Ok(false);
        }
        let etag = etag.ok_or_else(|| Failure::new(API_FAILED, format!("GET {path}: no ETag")))?;
        let body = json!({ "description": description_of(&project)?, "config": config });
        match client.send("PUT", path, Some(&body), Some(&etag))?.0 {
            Answer::Sync(_) => return Ok(true),
            Answer::Error(412, _) => {}
            answer => return Err(Failure::new(API_FAILED, format!("PUT {path}: {answer:?}"))),
        }
        found = client
            .get(path)?
            .ok_or_else(|| Failure::new(API_FAILED, format!("GET {path}: not found")))?;
    }
}

/// The description a `PUT` carries. Incus stores an empty description when the body omits it.
fn description_of(project: &Value) -> Result<String, Failure> {
    match project.get("description") {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err(Failure::new(
            "incus.api_failed",
            "description is not a string",
        )),
    }
}

fn config_of(project: &Value) -> Result<BTreeMap<String, String>, Failure> {
    match project.get("config") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(value) => string_map(value)
            .ok_or_else(|| Failure::new(API_FAILED, "a config value that is not a string")),
    }
}

fn holds(project: &Value, input: &EnsureInput) -> bool {
    let Some(config) = project.get("config") else {
        return false;
    };
    input
        .config
        .iter()
        .all(|(key, value)| config.get(key).and_then(Value::as_str) == Some(value.as_str()))
        && input.unset.iter().all(|key| config.get(key).is_none())
}

fn owned(project: &Value, name: &str) -> Result<(), Failure> {
    if project.get("name").and_then(Value::as_str) == Some(name) {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.api_failed",
            "the project answer names another project",
        ))
    }
}

fn users(project: &Value, name: &str) -> Result<bool, Failure> {
    // Incus `projectIsEmpty` ignores exactly this project's default profile. `features.profiles=true` creates
    // that profile, and deleting the project is what removes it.
    let profile = default_profile(name);
    match project.get("used_by") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Array(users)) => Ok(users
            .iter()
            .any(|user| user.as_str() != Some(profile.as_str()))),
        Some(_) => Err(Failure::new("incus.api_failed", "used_by is not a list")),
    }
}

/// The URL Incus records for this project's automatic default profile.
///
/// `URL::Project` adds `?project=` only when the name is not `default`. Names this action admits need no escaping.
fn default_profile(name: &str) -> String {
    if name == "default" {
        "/1.0/profiles/default".to_owned()
    } else {
        format!("/1.0/profiles/default?project={name}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    fn config() -> Value {
        json!({
            "features.images": "true",
            "features.profiles": "true",
            "features.networks": "false",
            "restricted": "true",
            "restricted.networks.access": "br0",
            "restricted.containers.privilege": "isolated",
            "restricted.devices.disk": "allow",
            "restricted.devices.proxy": "allow",
            "restricted.snapshots": "allow",
            "restricted.backups": "allow",
            "limits.virtual-machines": "0"
        })
    }

    fn order(socket: &str, state: &str, config: &Value, unset: &Value) -> Value {
        json!({ "socket": socket, "name": "inst", "state": state, "config": config, "unset": unset, "timeout_ms": 5000 })
    }

    #[test]
    fn a_missing_project_is_created_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let body = order(&fake.socket(), "present", &config(), &json!([]));
        assert_eq!(incus_fixture!(project_ensure, &body).expect("create"), 1);
        assert_eq!(incus_fixture!(project_ensure, &body).expect("again"), 0);
        let methods: Vec<_> = fake.calls().into_iter().map(|call| call.method).collect();
        assert_eq!(methods, ["GET", "POST", "GET", "GET"]);
        assert_eq!(
            fake.doc("/1.0/projects/inst").expect("stored")["config"]["features.networks"],
            "false"
        );
    }

    #[test]
    fn an_unset_key_is_removed_and_a_repeat_only_reads() {
        let fake = Fake::new();
        let mut stored = config();
        stored["restricted.devices.disk.paths"] = json!("/");
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": stored, "used_by": [] }),
        );
        fake.insert(
            "/1.0/projects/other",
            json!({ "name": "other", "config": { "restricted": "false" } }),
        );
        let body = order(
            &fake.socket(),
            "present",
            &config(),
            &json!(["restricted.devices.disk.paths"]),
        );
        assert_eq!(incus_fixture!(project_ensure, &body).expect("put"), 1);
        assert_eq!(fake.calls()[1].method, "PUT");
        assert_eq!(fake.calls()[1].if_match.as_deref(), Some("\"t1\""));
        assert!(fake.calls()[1].body["config"]
            .get("restricted.devices.disk.paths")
            .is_none());
        assert!(fake.doc("/1.0/projects/inst").expect("doc")["config"]
            .get("restricted.devices.disk.paths")
            .is_none());
        assert_eq!(incus_fixture!(project_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.doc("/1.0/projects/other").expect("other")["config"]["restricted"],
            "false"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn absence_deletes_only_an_unused_project() {
        let fake = Fake::new();
        let socket = fake.socket();
        fake.insert("/1.0/projects/inst", json!({ "name": "inst", "description": "", "config": {}, "used_by": ["/1.0/instances/app"] }));
        let absent = order(&socket, "absent", &json!({}), &json!([]));
        assert_eq!(
            incus_fixture!(project_ensure, &absent)
                .expect_err("used")
                .code,
            "incus.project_in_use"
        );
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "other", "description": "", "config": {}, "used_by": [] }),
        );
        assert_eq!(
            incus_fixture!(project_ensure, &absent)
                .expect_err("name")
                .code,
            "incus.api_failed"
        );
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": {}, "used_by": [] }),
        );
        assert_eq!(incus_fixture!(project_ensure, &absent).expect("delete"), 1);
        assert_eq!(incus_fixture!(project_ensure, &absent).expect("again"), 0);
        assert!(fake.doc("/1.0/projects/inst").is_none());
    }

    #[test]
    fn a_one_key_change_puts_the_config_that_will_be_stored() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/inst",
            json!({
                "name": "inst",
                "description": "container host",
                "config": {
                    "features.images": "true",
                    "restricted": "true",
                    "restricted.snapshots": "block",
                    "restricted.devices.disk": "managed",
                    "limits.cpu": "2"
                },
                "used_by": []
            }),
        );
        let body = order(
            &fake.socket(),
            "present",
            &json!({ "features.images": "false" }),
            &json!([]),
        );
        assert_eq!(incus_fixture!(project_ensure, &body).expect("put"), 1);
        let put = &fake.calls()[1];
        assert_eq!(put.method, "PUT");
        assert_eq!(put.if_match.as_deref(), Some("\"t1\""));
        assert_eq!(put.body["description"], "container host");
        let sent = put.body["config"].as_object().expect("config");
        assert_eq!(sent.len(), 5);
        assert_eq!(sent["features.images"], "false");
        assert_eq!(sent["restricted.snapshots"], "block");
        assert_eq!(sent["restricted.devices.disk"], "managed");
        assert_eq!(sent["limits.cpu"], "2");
        let stored = fake.doc("/1.0/projects/inst").expect("stored");
        assert_eq!(stored["description"], "container host");
        assert_eq!(stored["config"]["restricted.snapshots"], "block");
        assert_eq!(stored["config"]["limits.cpu"], "2");
        assert_eq!(stored["config"]["features.images"], "false");
        assert_eq!(incus_fixture!(project_ensure, &body).expect("again"), 0);
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "PUT")
                .count(),
            1
        );
    }

    #[test]
    fn an_update_overtaken_by_another_writer_keeps_what_that_writer_stored() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": { "restricted": "true" }, "used_by": [] }),
        );
        fake.overtake_next_write(
            "/1.0/projects/inst",
            json!({ MIGRATION_SERVERS_KEY: "10.0.0.7:8444" }),
        );
        let body = order(
            &fake.socket(),
            "present",
            &json!({ "restricted.snapshots": "allow" }),
            &json!([]),
        );
        assert_eq!(incus_fixture!(project_ensure, &body).expect("put"), 1);
        assert_eq!(
            fake.doc("/1.0/projects/inst").expect("stored")["config"],
            json!({
                "restricted": "true",
                "restricted.snapshots": "allow",
                MIGRATION_SERVERS_KEY: "10.0.0.7:8444"
            })
        );
        let writes: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|call| call.method == "PUT")
            .map(|call| call.if_match)
            .collect();
        assert_eq!(writes, [Some("\"t1\"".into()), Some("\"t2\"".into())]);
    }

    /// The servers `inst` lists after one grant of `server` over `stored`, and how many writes that took.
    fn granted(stored: Option<&str>, server: &str) -> (Value, usize) {
        let fake = Fake::new();
        fake.insert(
            "/1.0",
            json!({ "api_extensions": [MIGRATION_SERVERS_EXTENSION] }),
        );
        let mut config = json!({ "restricted": "true" });
        if let Some(stored) = stored {
            config[MIGRATION_SERVERS_KEY] = json!(stored);
        }
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": config, "used_by": [] }),
        );
        let client = connect(Some(&fake.socket()), 5000, &["inst"]).expect("client");
        allow_migration_server(&client, "inst", server).expect("granted");
        let config = &fake.doc("/1.0/projects/inst").expect("stored")["config"];
        assert_eq!(config["restricted"], "true");
        let writes = fake.calls().iter().filter(|c| c.method == "PUT").count();
        (config[MIGRATION_SERVERS_KEY].clone(), writes)
    }

    #[test]
    fn a_migration_server_is_listed_once_beside_the_servers_already_there() {
        let web = "10.0.0.7:8444";
        for (stored, listed, writes) in [
            (None, "10.0.0.7:8444", 1),
            (Some("10.0.0.7:8444"), "10.0.0.7:8444", 0),
            (
                Some("backup.lan, 10.0.0.7:8444"),
                "backup.lan, 10.0.0.7:8444",
                0,
            ),
            (Some("backup.lan, ,"), "backup.lan,10.0.0.7:8444", 1),
            // Incus compares the port too, so the same host on another port is another server.
            (
                Some("10.0.0.7,10.0.0.7:84"),
                "10.0.0.7,10.0.0.7:84,10.0.0.7:8444",
                1,
            ),
        ] {
            assert_eq!(granted(stored, web), (json!(listed), writes), "{stored:?}");
        }
        assert_eq!(
            granted(Some("Web.lan:8444"), "web.LAN:8444"),
            (json!("Web.lan:8444"), 0)
        );
    }

    #[test]
    fn concurrent_grants_and_ensures_of_one_project_all_stay() {
        let fake = Fake::new();
        fake.insert(
            "/1.0",
            json!({ "api_extensions": [MIGRATION_SERVERS_EXTENSION] }),
        );
        fake.insert(
            "/1.0/projects/inst",
            json!({ "name": "inst", "description": "", "config": {}, "used_by": [] }),
        );
        let client = connect(Some(&fake.socket()), 30_000, &["inst"]).expect("client");
        let servers: Vec<String> = (1..=6).map(|n| format!("10.0.0.{n}:8444")).collect();
        std::thread::scope(|scope| {
            for server in &servers {
                scope.spawn(|| allow_migration_server(&client, "inst", server).expect("granted"));
            }
            for key in ["restricted.snapshots", "restricted.backups"] {
                let body = order(
                    &fake.socket(),
                    "present",
                    &json!({ key: "allow" }),
                    &json!([]),
                );
                scope.spawn(move || incus_fixture!(project_ensure, &body).expect("ensured"));
            }
        });
        let stored = fake.doc("/1.0/projects/inst").expect("stored");
        assert_eq!(stored["config"]["restricted.snapshots"], "allow");
        assert_eq!(stored["config"]["restricted.backups"], "allow");
        let mut listed: Vec<_> = split_servers(
            stored["config"][MIGRATION_SERVERS_KEY]
                .as_str()
                .expect("servers"),
        )
        .collect();
        listed.sort_unstable();
        assert_eq!(listed, servers);
    }

    #[test]
    fn a_change_waits_for_a_held_project_until_its_deadline() {
        let fake = Fake::new();
        let within = |ms| {
            crate::NodeSystem::new(
                fake.socket(),
                std::time::Instant::now() + std::time::Duration::from_millis(ms),
            )
        };
        let held = Held::take(&within(5000), "held").expect("free");
        assert_eq!(
            Held::take(&within(20), "held").err().expect("held").code,
            TIMEOUT
        );
        drop(Held::take(&within(5000), "other").expect("another project is free"));
        drop(held);
        drop(Held::take(&within(5000), "held").expect("free again"));
    }

    #[test]
    fn an_incus_without_the_restriction_gets_no_key() {
        let fake = Fake::new();
        fake.insert("/1.0", json!({ "api_extensions": ["projects"] }));
        let client = connect(Some(&fake.socket()), 5000, &["inst"]).expect("client");
        allow_migration_server(&client, "inst", "10.0.0.7:8444").expect("nothing to grant");
        let targets: Vec<_> = fake.calls().into_iter().map(|call| call.target).collect();
        assert_eq!(targets, ["/1.0"]);
    }

    #[test]
    fn the_projects_own_default_profile_does_not_block_removal() {
        let fake = Fake::new();
        let socket = fake.socket();
        let absent = order(&socket, "absent", &json!({}), &json!([]));
        fake.insert(
            "/1.0/projects/inst",
            json!({
                "name": "inst",
                "description": "",
                "config": { "features.profiles": "true" },
                "used_by": ["/1.0/profiles/default?project=inst"]
            }),
        );
        assert_eq!(
            incus_fixture!(project_ensure, &absent).expect("own default profile"),
            1
        );
        assert!(fake.doc("/1.0/projects/inst").is_none());

        for used_by in [
            json!(["/1.0/profiles/default?project=inst", "/1.0/instances/app"]),
            json!(["/1.0/profiles/apps?project=inst"]),
            json!(["/1.0/profiles/default?project=other"]),
            json!(["/1.0/profiles/default"]),
        ] {
            fake.insert(
                "/1.0/projects/inst",
                json!({
                    "name": "inst",
                    "description": "",
                    "config": { "features.profiles": "true" },
                    "used_by": used_by
                }),
            );
            assert_eq!(
                incus_fixture!(project_ensure, &absent)
                    .expect_err("other user")
                    .code,
                "incus.project_in_use"
            );
            assert!(fake.doc("/1.0/projects/inst").is_some());
        }

        fake.insert(
            "/1.0/projects/default",
            json!({
                "name": "default",
                "description": "",
                "config": { "features.profiles": "true" },
                "used_by": ["/1.0/profiles/default"]
            }),
        );
        let default_project = json!({
            "socket": socket,
            "name": "default",
            "state": "absent",
            "timeout_ms": 5000
        });
        assert_eq!(
            incus_fixture!(project_ensure, &default_project).expect("default project"),
            1
        );
        fake.insert(
            "/1.0/projects/default",
            json!({
                "name": "default",
                "description": "",
                "config": { "features.profiles": "true" },
                "used_by": ["/1.0/profiles/default?project=default"]
            }),
        );
        assert_eq!(
            incus_fixture!(project_ensure, &default_project)
                .expect_err("queried default")
                .code,
            "incus.project_in_use"
        );
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "DELETE")
                .count(),
            2
        );
    }

    #[test]
    fn a_restriction_value_outside_its_key_sends_nothing() {
        let fake = Fake::new();
        let socket = fake.socket();
        for (key, value) in [
            ("restricted.snapshots", "deny"),
            ("restricted.snapshots", "managed"),
            ("restricted.backups", "managed"),
            ("restricted.devices.disk", "deny"),
            ("restricted.devices.proxy", "managed"),
            ("restricted.containers.nesting", "deny"),
            ("restricted.containers.interception", "managed"),
            ("restricted.containers.lowlevel", "full"),
            ("restricted.containers.privilege", "block"),
        ] {
            let body = order(&socket, "present", &json!({ key: value }), &json!([]));
            assert_eq!(
                incus_fixture!(project_ensure, &body)
                    .expect_err("value")
                    .code,
                "incus.input_invalid",
                "{key}={value}"
            );
        }
        assert!(fake.calls().is_empty(), "an invalid value sends no request");

        let admitted = order(
            &socket,
            "present",
            &json!({
                "restricted.devices.disk": "managed",
                "restricted.snapshots": "block",
                "restricted.backups": "block",
                "restricted.containers.interception": "full"
            }),
            &json!([]),
        );
        assert_eq!(
            incus_fixture!(project_ensure, &admitted).expect("per-key values"),
            1
        );
        let stored = fake.doc("/1.0/projects/inst").expect("created");
        assert_eq!(stored["config"]["restricted.devices.disk"], "managed");
        assert_eq!(stored["config"]["restricted.snapshots"], "block");
        assert_eq!(stored["config"]["restricted.backups"], "block");
        assert_eq!(
            stored["config"]["restricted.containers.interception"],
            "full"
        );
    }
}
