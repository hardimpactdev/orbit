//! `instance.connection_environment`: what an Instance's attached databases and websocket app need in its container, as
//! Orbit's `instance.connection_environment` run does after `instance:database:add` and `instance:websocket:add`:
//!
//! 1. The container's paths to the servers it uses. Orbit adds an ACL egress rule to the server's address; Omega's
//!    PostgreSQL listens on its node's loopback only, so the path is an Incus proxy device that listens on the
//!    container's `127.0.0.1:<port>` and connects to the node's `127.0.0.1:<port>`.
//! 2. The keys in `.env`, changed in place by Orbit's `.env` editor ([`super::dotenv`]); the lines Orbit wrote for keys
//!    that left go. The file keeps its owner and mode; a link or any other entry that is not a regular file is refused.
//! 3. When `.env` changed: Laravel's cached configuration goes and the Instance's running units restart.

use serde::Deserialize;
use serde_json::{Value, json};

use super::dotenv::{self, Pair, Written};
use super::incus::{instance_path, query, run, run_bytes};
use super::{Context, container_name, exec, in_workspace, parse, project, push_file};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    environment: Environment,
    /// Every path the Instance's attachments need, present or not.
    #[serde(default)]
    paths: Vec<Path>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Environment {
    /// Keys to write. Their values are secrets.
    #[serde(default)]
    set: Vec<Pair>,
    /// Lines Orbit wrote that must go.
    #[serde(default)]
    remove: Vec<Written>,
}

/// One proxy device: the container's `127.0.0.1:<port>` to the node's `127.0.0.1:<port>`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Path {
    name: String,
    port: u16,
    present: bool,
}

/// A device name the Gateway may use: lowercase letters, digits and inner hyphens, at most 40.
fn valid_device(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=40).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && !name.ends_with('-')
}

/// The proxy device's configuration.
fn proxy(port: u16) -> Value {
    let end = format!("tcp:127.0.0.1:{port}");
    json!({"type": "proxy", "listen": end, "connect": end, "bind": "instance"})
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, paths, restarted}`:
/// key names, never a value.
pub fn connection_environment(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: Params = parse(params)?;
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    dotenv::check(&p.environment.set, &p.environment.remove)?;
    if let Some(bad) = p
        .paths
        .iter()
        .find(|d| !valid_device(&d.name) || d.port == 0)
    {
        return Err(format!("path {:?} has an invalid name or port", bad.name));
    }
    let s = &ctx.roles;
    let project = project(s);
    let name = container_name(p.instance_id);
    let container = query(&instance_path(&project, &name))?
        .ok_or_else(|| format!("container {name} not found"))?;
    if container["status"] != "Running" {
        return Err(format!(
            "process.target_inactive: container {name} is not running"
        ));
    }

    let paths = converge_paths(&project, &name, &container["devices"], &p.paths)?;

    let file = format!("{}/.env", p.application);
    let (uid, gid, mode) = regular_file(&project, &name, &file)?;
    let source = format!("{name}{file}");
    let bytes = run_bytes(
        60,
        &["incus", "file", "pull", "--project", &project, &source, "-"],
        None,
    )?;
    let (changed, report) = dotenv::apply(&bytes, &p.environment.set, &p.environment.remove)
        .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?;
    let mut restarted = Vec::new();
    if let Some(content) = &changed {
        push_file(&project, &name, &file, &uid, &gid, &mode, content)?;
        restarted = refresh(&s.prefix, &project, &name, &p.application)?;
    }
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(if changed.is_some() {
        "changed"
    } else {
        "unchanged"
    });
    Ok(json!({"environment": environment, "paths": paths, "restarted": restarted}))
}

/// Adds, replaces or removes each named proxy device. Answers the names whose device changed.
fn converge_paths(
    project: &str,
    name: &str,
    devices: &Value,
    paths: &[Path],
) -> Result<Vec<String>, String> {
    let mut changed = Vec::new();
    for path in paths {
        let current = devices.get(&path.name);
        let wanted = proxy(path.port);
        match (current, path.present) {
            (Some(c), true) if *c == wanted => continue,
            (None, false) => continue,
            (Some(c), _) if c["type"] != "proxy" => {
                return Err(format!(
                    "device {} of {name} is not Orbit's proxy",
                    path.name
                ));
            }
            (Some(_), _) => {
                run(
                    60,
                    &[
                        "incus",
                        "config",
                        "device",
                        "remove",
                        "--project",
                        project,
                        name,
                        &path.name,
                    ],
                    None,
                )?;
            }
            (None, true) => {}
        }
        if path.present {
            let end = format!("tcp:127.0.0.1:{}", path.port);
            let listen = format!("listen={end}");
            let connect = format!("connect={end}");
            run(
                60,
                &[
                    "incus",
                    "config",
                    "device",
                    "add",
                    "--project",
                    project,
                    name,
                    &path.name,
                    "proxy",
                    &listen,
                    &connect,
                    "bind=instance",
                ],
                None,
            )?;
        }
        changed.push(path.name.clone());
    }
    Ok(changed)
}

/// The owner (uid, gid) and mode of a regular file in the container. A link, a missing file or any other entry fails.
fn regular_file(project: &str, name: &str, path: &str) -> Result<(String, String, String), String> {
    let out = exec(
        project,
        name,
        30,
        &["stat", "-c", "%F %u %g %a", "--", path],
        None,
    )
    .map_err(|_| format!("env.configuration_invalid: {path} is missing"))?;
    let fields: Vec<&str> = out.trim().rsplitn(4, ' ').collect();
    match fields.as_slice() {
        [mode, gid, uid, kind] if *kind == "regular file" || *kind == "regular empty file" => {
            Ok(((*uid).to_owned(), (*gid).to_owned(), format!("0{mode}")))
        }
        _ => Err(format!(
            "env.configuration_invalid: {path} is not a regular file"
        )),
    }
}

/// Removes Laravel's cached configuration (what `config:clear` removes) and restarts the Instance's running units, as
/// Orbit's refresh does after a changed `.env`. Answers the restarted units.
fn refresh(
    prefix: &str,
    project: &str,
    name: &str,
    application: &str,
) -> Result<Vec<String>, String> {
    let cached = format!("{application}/bootstrap/cache/config.php");
    exec(project, name, 30, &["rm", "-f", "--", &cached], None)?;
    let pattern = format!("{prefix}-*.service");
    let listed = exec(
        project,
        name,
        30,
        &[
            "systemctl",
            "list-units",
            "--plain",
            "--no-legend",
            "--state=active",
            "--",
            &pattern,
        ],
        None,
    )?;
    let units: Vec<String> = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    if !units.is_empty() {
        let mut argv = vec!["systemctl", "try-restart", "--"];
        argv.extend(units.iter().map(String::as_str));
        exec(project, name, 120, &argv, None)?;
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_names_and_proxy_config() {
        assert!(valid_device("database-5432"));
        for bad in ["", "-a", "a-", "A", "a_b", &"a".repeat(41)] {
            assert!(!valid_device(bad), "{bad:?}");
        }
        assert_eq!(
            proxy(5432),
            json!({"type": "proxy", "listen": "tcp:127.0.0.1:5432", "connect": "tcp:127.0.0.1:5432", "bind": "instance"})
        );
    }

    #[test]
    fn params_refuse_unknown_members_and_values_stay_out_of_errors() {
        let err = parse::<Params>(&json!({"instance_id": 1, "application": "/srv/workspace",
            "environment": {"set": []}, "x": 1}))
        .unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
        let ctx = crate::executor::tests::ctx();
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/srv/workspace",
                "environment": {"set": [{"key": "DB_PASSWORD", "value": "s3cret\n"}]}}),
        )
        .unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
        let err = connection_environment(
            &ctx,
            &json!({"instance_id": 1, "application": "/etc",
                "environment": {"set": []}}),
        )
        .unwrap_err();
        assert!(err.contains("inside the workspace"), "{err}");
    }
}
