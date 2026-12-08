//! Process presets: a Project process whose command Orbit owns. A Project process names its
//! preset with the preset's definition command; an Instance's Process gets the command placed in
//! its container.
//!
//! - `vite`: the Project's own `node_modules/.bin/vite` in the application folder, on the fixed
//!   container port 5173 under `--base=/__orbit/vite/`. Excluded from default Instances (Orbit's
//!   `servesVite`).
//! - `vp-dev`: `vp dev` on the same port under `/__orbit/vite/`. The agent resolves the bare `vp`
//!   to the runtime folder's `current/bin/vp`. Runs on both default and copy Instances.
//!
//! The container's FrankenPHP proxies `https://<domain>/__orbit/vite*` to `127.0.0.1:5173`, and the
//! container's `/etc/<prefix>/instance.env` gives every development unit `APP_URL` and
//! `ORBIT_DEV_SERVER_ORIGIN=https://<domain>/__orbit/vite`, which a project's Vite config uses as
//! `server.origin`.

use serde_json::{Map, Value, json};

pub const VITE: &str = "vite";
pub const VP_DEV: &str = "vp-dev";

/// The port a preset dev server listens on in the Instance container.
pub const CONTAINER_PORT: u16 = 5173;

/// The same-origin path the container's FrankenPHP proxies to the dev server.
pub const DEV_SERVER_PATH: &str = "/__orbit/vite";

/// Keys an Instance Process's own environment never sets: its unit sets them (`Environment=`), and a Process's
/// environment file would override them.
pub const RESERVED_ENVIRONMENT_KEYS: [&str; 2] = ["PATH", "NODE_USE_SYSTEM_CA"];

/// The placeholder a vp-dev definition names its port with; the container port replaces it.
const PORT_PLACEHOLDER: &str = "${ORBIT_DEV_SERVER_PORT}";

/// Whether `preset` names a known preset.
pub fn is_known(preset: &str) -> bool {
    preset == VITE || preset == VP_DEV
}

/// The preset name recorded on a Process or Project process spec, if it is a known preset.
pub fn preset_of(spec: &Map<String, Value>) -> Option<&str> {
    spec.get("preset")
        .and_then(Value::as_str)
        .filter(|p| is_known(p))
}

/// Whether a Process spec binds `port` through its `PORT` environment variable or a `--port=<port>` /
/// `--port <port>` command argument (ported from Orbit's `ContainerProcesses::devServer` and
/// `gw:route_publication/container_site.rs`).
pub fn uses_container_port(spec: &Map<String, Value>, port: u16) -> bool {
    let port_text = port.to_string();
    if let Some(env) = spec.get("environment").and_then(Value::as_object)
        && env.get("PORT").and_then(Value::as_str) == Some(port_text.as_str())
    {
        return true;
    }
    let flag = format!("--port={port_text}");
    let args: Vec<&str> = spec
        .get("command")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    args.contains(&flag.as_str())
        || args
            .windows(2)
            .any(|pair| pair == ["--port", port_text.as_str()])
}

/// Removes the keys an Instance Process's unit sets itself from its own environment.
pub fn strip_reserved(env: &mut Map<String, Value>) {
    for key in RESERVED_ENVIRONMENT_KEYS {
        env.remove(key);
    }
}

/// The command a Project process with `preset` must have, or `None` for an unknown preset.
pub fn definition_command(preset: &str) -> Option<Value> {
    match preset {
        VITE => Some(vite_definition_argv()),
        VP_DEV => Some(vp_dev_argv(PORT_PLACEHOLDER)),
        _ => None,
    }
}

/// The command an Instance's Process with `preset` runs, for the application folder in its
/// container, or `None` for an unknown preset. Both `vite` and `vp-dev` run with
/// `--base=/__orbit/vite/` so Caddy's `/__orbit/vite/*` proxy reaches them directly.
pub fn container_command(preset: &str, application: &str) -> Option<Value> {
    match preset {
        VITE => Some(vite_container_argv(&format!(
            "{}/node_modules/.bin/vite",
            application.trim_end_matches('/')
        ))),
        VP_DEV => Some(vp_dev_argv(&CONTAINER_PORT.to_string())),
        _ => None,
    }
}

fn vite_definition_argv() -> Value {
    json!([
        "vite",
        "--host=0.0.0.0",
        format!("--port={CONTAINER_PORT}"),
        "--strictPort"
    ])
}

fn vite_container_argv(executable: &str) -> Value {
    json!([
        executable,
        "--host=0.0.0.0",
        format!("--port={CONTAINER_PORT}"),
        "--strictPort",
        format!("--base={DEV_SERVER_PATH}/")
    ])
}

fn vp_dev_argv(port: &str) -> Value {
    json!([
        "vp",
        "dev",
        "--host=0.0.0.0",
        format!("--port={port}"),
        "--strictPort",
        format!("--base={DEV_SERVER_PATH}/")
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vite_runs_the_projects_own_vite() {
        assert_eq!(
            definition_command(VITE).unwrap(),
            json!(["vite", "--host=0.0.0.0", "--port=5173", "--strictPort"])
        );
        assert_eq!(
            container_command(VITE, "/srv/workspace/").unwrap(),
            json!([
                "/srv/workspace/node_modules/.bin/vite",
                "--host=0.0.0.0",
                "--port=5173",
                "--strictPort",
                "--base=/__orbit/vite/"
            ])
        );
    }

    #[test]
    fn vp_dev_takes_the_container_port() {
        assert_eq!(
            definition_command(VP_DEV).unwrap(),
            json!([
                "vp",
                "dev",
                "--host=0.0.0.0",
                "--port=${ORBIT_DEV_SERVER_PORT}",
                "--strictPort",
                "--base=/__orbit/vite/"
            ])
        );
        assert_eq!(
            container_command(VP_DEV, "/srv/workspace").unwrap(),
            json!([
                "vp",
                "dev",
                "--host=0.0.0.0",
                "--port=5173",
                "--strictPort",
                "--base=/__orbit/vite/"
            ])
        );
        assert!(definition_command("other").is_none());
        assert!(!is_known("other"));
    }

    #[test]
    fn an_instance_process_keeps_none_of_its_units_own_keys() {
        let mut env = Map::from_iter([
            ("PATH".into(), json!("/bad")),
            ("NODE_USE_SYSTEM_CA".into(), json!("0")),
            ("CUSTOM".into(), json!("keep")),
        ]);
        strip_reserved(&mut env);
        assert_eq!(env, Map::from_iter([("CUSTOM".into(), json!("keep"))]));
    }
}
