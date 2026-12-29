//! An Instance's `.env`: `env:update` writes one key's line and then stores it; `env:sync` writes every stored key.
//!
//! The values are the Instance's `environment`, one encrypted row per key (`APP_KEY`). Both commands run the same
//! Operation kind, `instance.sync_environment`: the node writes the named keys' lines into `.env` and leaves every other
//! line as it is ([`action::INSTANCE_SYNC_ENVIRONMENT`]). The Operation's input holds key names only. `env:sync` reads
//! the values from the store when it runs; `env:update` holds its new value in the running task ([`update`]) and
//! stores it after the node confirms the value is in the file. A kept reference fails an explicit update. A Hub
//! restart fails these short Operations. The result names keys and never a value.
//!
//! Admission checks the stored configuration as Orbit's `InstanceEnvironmentValidator` does: key names, value size, the
//! number of keys and the size of the file they make. Orbit stores each value as written, so a value holds no
//! `{{instance.*}}` placeholder to expand, and a value is one line, as the node's `.env` editor writes it.

use crate::operations::JobError;

use super::instances::{application, load, render_env};
use crate::db::{instances::Instance, projects::Project};
use crate::split_services;
use orbit_proto::action;
use orbit_proto::production::ReleaseRole;
use serde_json::{Map, Value, json};
use std::time::Instant;

use super::{JobResult, db_err, require_online, send_action, send_step};
use crate::{AppState, db::instances as idb};

pub use super::kinds::INSTANCE_ENVIRONMENT as KIND;

/// Orbit's bounds (`InstanceEnvironmentValidator`).
pub const MAX_KEYS: usize = 1_024;
pub const MAX_VALUE_BYTES: usize = 65_536;
pub const MAX_FILE_BYTES: usize = 1_048_576;
const MAX_KEY_BYTES: usize = 255;

/// The rule a stored configuration breaks, named as Orbit names it in `details.rule`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub rule: &'static str,
    pub key: Option<String>,
}

impl Invalid {
    fn new(rule: &'static str, key: Option<&str>) -> Self {
        Self {
            rule,
            key: key.map(str::to_owned),
        }
    }
}

/// A key name: a letter or `_`, then letters, digits or `_`, at most 255.
pub fn valid_key(key: &str) -> bool {
    let mut bytes = key.bytes();
    key.len() <= MAX_KEY_BYTES
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Checks the whole configuration after a change. Errors name the rule and the key, never a value.
pub fn validate(values: &Map<String, Value>) -> Result<(), Invalid> {
    if values.len() > MAX_KEYS {
        return Err(Invalid::new("key_count", None));
    }
    let mut file = 0;
    for (key, value) in values {
        if !valid_key(key) {
            return Err(Invalid::new("key", Some(key)));
        }
        let value = value.as_str().unwrap_or_default();
        if value.len() > MAX_VALUE_BYTES || value.contains(['\0', '\n', '\r']) {
            return Err(Invalid::new("value", Some(key)));
        }
        // Each line: the key, `=`, the value quoted with every byte escaped at worst, and the line break.
        file += key.len() + 4 + 2 * value.len();
        if file > MAX_FILE_BYTES {
            return Err(Invalid::new("file_size", Some(key)));
        }
    }
    Ok(())
}

/// The node's `set`: each named key with its line text after `=`. Keys no longer stored are skipped. Secrets.
fn lines(stored: &Map<String, Value>, keys: &[String]) -> Vec<Value> {
    keys.iter()
        .filter_map(|k| stored.get(k).map(|v| (k, v)))
        .map(|(k, v)| json!({"key": k, "value": super::instances::render_value(v)}))
        .collect()
}

/// The Operation's input: the Instance, the command, the key names it writes and whether the file holds only those.
pub fn input(instance_id: i64, command: &str, keys: &[String], force: bool) -> Value {
    json!({"instance_id": instance_id, "operation": command, "keys": keys, "force": force})
}

/// Writes `keys` of the Instance's stored values into its `.env` on its node, from the store as it is now; with `force`
/// the file holds only those keys afterwards (Orbit's `env:sync --force`). Answers the node's report (key names) and the
/// stored key count.
pub async fn job(
    state: AppState,
    instance_id: i64,
    command: String,
    keys: Vec<String>,
    force: bool,
) -> JobResult {
    write(
        &state,
        instance_id,
        command,
        Edit::stored(keys),
        force,
        None,
    )
    .await
}

/// `env:update`'s job: writes `set` into the Instance's `.env`, then stores the values the node confirmed. A failed
/// write or a kept reference stores nothing. The values live only in this task until they are stored.
pub async fn update(state: AppState, instance_id: i64, set: Map<String, Value>) -> JobResult {
    let out = write_pending(&state, instance_id, &set).await?;
    crate::db::transaction(async |_| {
        for (key, value) in &set {
            idb::put_environment(instance_id, key, value).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    Ok(out)
}

/// [`job`]'s `update` of `keys`, sent as the job's named step `step`, so a job that writes the same keys more than
/// once (a rollback after a forward write) keeps each order's id when it runs again after a Hub restart.
pub async fn write_step(
    state: &AppState,
    instance_id: i64,
    keys: Vec<String>,
    step: &str,
) -> JobResult {
    let edit = Edit::stored(keys);
    write(state, instance_id, "update".into(), edit, false, Some(step)).await
}

/// Writes candidate values to an Instance's `.env` without storing them.
pub async fn write_pending(
    state: &AppState,
    instance_id: i64,
    pending: &Map<String, Value>,
) -> JobResult {
    let edit = Edit {
        keys: pending.keys().cloned().collect(),
        pending,
        remove: &[],
    };
    write(state, instance_id, "update".into(), edit, false, None).await
}

/// Removes from the Instance's `.env` each line `(key, value)` that Orbit wrote as `KEY=value` (`value` rendered as its
/// line holds it), sent as the job's named step `step`. A line someone changed since stays. The key must no longer be
/// stored: a stored key is written, not removed.
pub async fn remove_step(
    state: &AppState,
    instance_id: i64,
    lines: &[(String, String)],
    step: &str,
) -> JobResult {
    let remove: Vec<Value> = lines
        .iter()
        .map(|(k, v)| json!({"key": k, "fingerprint": super::attach::fingerprint(k, v)}))
        .collect();
    let edit = Edit {
        keys: Vec::new(),
        pending: &Map::new(),
        remove: &remove,
    };
    write(state, instance_id, "update".into(), edit, false, Some(step)).await
}

/// What one write changes in `.env`.
struct Edit<'a> {
    /// Keys to write from the store, with `pending` values over the stored ones.
    keys: Vec<String>,
    /// Values not stored yet. Secrets.
    pending: &'a Map<String, Value>,
    /// Lines Orbit wrote that must go, as the node's `remove` entries (key and fingerprint).
    remove: &'a [Value],
}

impl Edit<'static> {
    /// Writes `keys` as the store holds them.
    fn stored(keys: Vec<String>) -> Self {
        static NONE: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
        Edit {
            keys,
            pending: &NONE,
            remove: &[],
        }
    }
}

/// Writes `edit` into the Instance's `.env` on its node.
async fn write(
    state: &AppState,
    instance_id: i64,
    command: String,
    edit: Edit<'_>,
    force: bool,
    step: Option<&str>,
) -> JobResult {
    let Edit {
        keys,
        pending,
        remove,
    } = edit;
    let i = idb::get(instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {instance_id} was removed"))?;
    require_online(state, &i.node).await?;
    let project = crate::db::projects::get_project_by_id(i.project_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            format!(
                "project {} of instance {instance_id} was removed",
                i.project_id
            )
        })?;
    let mut environment = i.environment.clone();
    environment.extend(pending.clone());
    let set = lines(&environment, &keys);
    if set.is_empty() && remove.is_empty() {
        return Err(JobError::coded(
            "env.configuration_missing",
            format_args!("instance {instance_id} stores none of the keys to write"),
        ));
    }
    let requested: Vec<&str> = set.iter().filter_map(|l| l["key"].as_str()).collect();
    let mut params = json!({
        "instance_id": instance_id,
        "application": super::instances::application(&i, &project),
        "set": set,
        "replace": force,
    });
    if !remove.is_empty() {
        params["remove"] = json!(remove);
    }
    let out = match step {
        Some(step) => {
            send_step(
                state,
                &i.node,
                action::INSTANCE_SYNC_ENVIRONMENT,
                step,
                params,
            )
            .await?
        }
        None => send_action(state, &i.node, action::INSTANCE_SYNC_ENVIRONMENT, params).await?,
    };
    let report = &out["environment"];
    let reports = |field: &str, key: &str| {
        report[field]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|entry| entry.as_str() == Some(key)))
    };
    for key in pending.keys() {
        if reports("kept", key) {
            return Err(JobError::coded(
                "env.write_failed",
                format_args!("the application .env kept the existing line for {key}"),
            ));
        }
        if !["written", "added", "unchanged"]
            .iter()
            .any(|field| reports(field, key))
        {
            return Err(JobError::coded(
                "env.write_failed",
                format_args!("the node did not confirm the value of {key}"),
            ));
        }
    }
    let applied: Vec<&str> = requested
        .into_iter()
        .filter(|key| !reports("kept", key))
        .collect();
    Ok(json!({
        "instance_id": instance_id,
        "operation": command,
        "force": force,
        "keys": applied,
        "key_count": environment.len(),
        "changed": report["status"] == "changed",
        "environment": report,
        "restarted": out["restarted"],
    }))
}

/// env.sync of a production Instance (Orbit's production `env:sync`): the live release gets the `.env` the Hub
/// renders from the Instance's values, its configuration cache again when it has one and a web server reload; then the
/// Instance's running Processes that restart on deploy restart. The next deploy renders the same `.env`. Before the
/// first release it contacts no node and answers `release: pending`.
pub async fn sync_environment(state: AppState, id: i64) -> JobResult {
    let (i, p) = load(id).await?;
    sync_environment_with(&state, &i, &p, None).await
}

/// Renders a release's `.env` from the supplied Instance, including any candidate values, in a named step.
pub async fn sync_environment_step(state: &AppState, i: &Instance, step: &str) -> JobResult {
    let p = super::instances::project_by_id(i.project_id).await?;
    sync_environment_with(state, i, &p, Some(step)).await
}

async fn sync_environment_with(
    state: &AppState,
    i: &Instance,
    p: &Project,
    step: Option<&str>,
) -> JobResult {
    let started = Instant::now();
    if i.release_live.is_none() {
        // No release holds a `.env` yet: the first release renders the stored values.
        return Ok(json!({"instance_id": i.id, "release": "pending"}));
    }
    require_online(state, &i.node).await?;
    let restart: Vec<Value> = crate::db::processes::list_processes(
        &crate::db::processes::Owner::Instance(i.id),
        None,
        1000,
    )
    .await
    .map_err(db_err)?
    .into_iter()
    .filter(|p| {
        p.desired_state == "running" && p.spec.get("restart_on_deploy") != Some(&json!(false))
    })
    .map(|p| json!({"process_id": p.id, "name": p.name}))
    .collect();
    let app = application(i, p);
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
        let peers = split_services::resolve_split_peers(&i.node, worker_node).await?;
        let prefix = step.unwrap_or("env-sync");
        let read_step = format!("{prefix}-worker-read");
        let exposed = split_services::read_worker_exposed_services(
            state,
            i.id,
            worker_node,
            Some(&read_step),
        )
        .await?;
        let web_env = split_services::web_environment(
            &i.environment,
            i.id,
            &state.domain_suffix,
            peers.worker_peer_v4,
            &exposed,
        );
        let web_params = json!({
            "flavor": "production",
            "role": ReleaseRole::Web,
            "instance_id": i.id,
            "application": app,
            "environment": render_env(&web_env),
            "restart": [],
        });
        let worker_env = super::attach::environment_on(i, worker_node)
            .await
            .map_err(db_err)?;
        let worker_params = json!({
            "flavor": "production",
            "role": ReleaseRole::Worker,
            "instance_id": i.id,
            "application": app,
            "environment": render_env(&worker_env),
            "restart": restart,
        });
        let web_step = format!("{prefix}-web");
        let worker_step = format!("{prefix}-worker");
        let web_out = super::send_step(
            state,
            &i.node,
            action::INSTANCE_RELEASE_ENVIRONMENT,
            &web_step,
            web_params,
        )
        .await?;
        let worker_out = super::send_step(
            state,
            worker_node,
            action::INSTANCE_RELEASE_ENVIRONMENT,
            &worker_step,
            worker_params,
        )
        .await?;
        let runtime = if web_out["runtime"] == "refreshed" || worker_out["runtime"] == "refreshed" {
            "refreshed"
        } else {
            "uncached"
        };
        let live = if web_out["live"].is_null() {
            &worker_out["live"]
        } else {
            &web_out["live"]
        };
        return Ok(json!({
            "instance_id": i.id,
            "live": live,
            "runtime": runtime,
            "restarted": worker_out["restarted"],
            "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        }));
    }
    let params = json!({
        "flavor": "production",
        "instance_id": i.id,
        "application": app,
        "environment": render_env(&i.environment),
        "restart": restart,
    });
    let out = match step {
        Some(step) => {
            super::send_step(
                state,
                &i.node,
                action::INSTANCE_RELEASE_ENVIRONMENT,
                step,
                params,
            )
            .await?
        }
        None => send_action(state, &i.node, action::INSTANCE_RELEASE_ENVIRONMENT, params).await?,
    };
    Ok(json!({
        "instance_id": i.id,
        "live": out["live"],
        "runtime": out["runtime"],
        "restarted": out["restarted"],
        "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
    }))
}

/// Writes development Instance `instance_id`'s `instance.env` for its domain now and restarts its running dev servers
/// when the file changed: after a Route domain change (`route:create`, `route:update`, `route:target:set`,
/// `instance:rename`). Only an active development Instance gets it. A sleeping one's node keeps the file and writes it
/// on the next wake, also a wake on a visit without the Hub, before visitors reach it. Answers whether it was sent.
pub async fn sync_dev_env(
    state: &AppState,
    i: &idb::Instance,
    step: &str,
    app_url_domain: Option<&str>,
) -> Result<bool, crate::operations::JobError> {
    if i.is_production() || i.status != idb::status::ACTIVE {
        return Ok(false);
    }
    require_online(state, &i.node).await?;
    let mut params = super::instances::dev_env(i).await?;
    params["instance_id"] = json!(i.id);
    if let Some(domain) = app_url_domain {
        let application = super::instances::application_of(i.id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("instance {} has no project", i.id))?;
        params["app_url"] = json!({"application": application, "domain": domain});
    }
    super::send_step(state, &i.node, action::INSTANCE_DEV_ENV, step, params).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), Value::from(*v)))
            .collect()
    }

    #[test]
    fn validate_follows_orbits_rules_and_names_no_value() {
        assert_eq!(validate(&map(&[("APP_KEY", "x"), ("_A1", "")])), Ok(()));
        for (key, rule) in [("1A", "key"), ("A-B", "key"), ("", "key")] {
            let err = validate(&map(&[(key, "v")])).unwrap_err();
            assert_eq!((err.rule, err.key.as_deref()), (rule, Some(key)));
        }
        assert!(!valid_key(&"A".repeat(256)));
        assert!(valid_key(&"A".repeat(255)));
        for value in ["a\nb", "a\rb", "a\0b"] {
            let err = validate(&map(&[("K", value)])).unwrap_err();
            assert_eq!((err.rule, err.key.as_deref()), ("value", Some("K")));
        }
        let big = "s".repeat(MAX_VALUE_BYTES + 1);
        assert_eq!(validate(&map(&[("K", &big)])).unwrap_err().rule, "value");
        let many: Map<String, Value> = (0..=MAX_KEYS)
            .map(|n| (format!("K{n}"), json!("v")))
            .collect();
        assert_eq!(validate(&many).unwrap_err().rule, "key_count");
        let wide = "w".repeat(MAX_VALUE_BYTES);
        let file: Map<String, Value> = (0..9).map(|n| (format!("K{n}"), json!(wide))).collect();
        let err = validate(&file).unwrap_err();
        assert_eq!(err.rule, "file_size");
    }

    #[test]
    fn lines_render_each_named_stored_key() {
        let stored = map(&[("A", "plain"), ("B", "has space"), ("C", "c")]);
        let set = lines(&stored, &["B".into(), "A".into(), "GONE".into()]);
        assert_eq!(
            set,
            [
                json!({"key": "B", "value": "\"has space\""}),
                json!({"key": "A", "value": "plain"}),
            ]
        );
    }
}
