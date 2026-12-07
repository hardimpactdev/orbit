//! Process presets: a Project process whose command Orbit owns. A Project process names its
//! preset with the preset's definition command; an Instance's Process gets the command placed in
//! its container.
//!
//! - `vite`: the Project's own `node_modules/.bin/vite` in the application folder, on the fixed
//!   container port 5173.
//! - `vp-dev`: `vp dev` on the same port under `/__orbit/vite/`. The agent resolves the bare `vp`
//!   to the runtime folder's `current/bin/vp`. A Project process may keep a vp-dev preset it has,
//!   but a new one may name only `vite`.

use serde_json::{Value, json};

pub const VITE: &str = "vite";
pub const VP_DEV: &str = "vp-dev";

/// The port a preset dev server listens on in the Instance container.
pub const CONTAINER_PORT: u16 = 5173;

/// The placeholder a vp-dev definition names its port with; the container port replaces it.
const PORT_PLACEHOLDER: &str = "${ORBIT_DEV_SERVER_PORT}";

/// Whether `preset` names a known preset.
pub fn is_known(preset: &str) -> bool {
    preset == VITE || preset == VP_DEV
}

/// The command a Project process with `preset` must have, or `None` for an unknown preset.
pub fn definition_command(preset: &str) -> Option<Value> {
    match preset {
        VITE => Some(vite_argv("vite")),
        VP_DEV => Some(vp_dev_argv(PORT_PLACEHOLDER)),
        _ => None,
    }
}

/// The command an Instance's Process with `preset` runs, for the application folder in its
/// container, or `None` for an unknown preset.
pub fn container_command(preset: &str, application: &str) -> Option<Value> {
    match preset {
        VITE => Some(vite_argv(&format!(
            "{}/node_modules/.bin/vite",
            application.trim_end_matches('/')
        ))),
        VP_DEV => Some(vp_dev_argv(&CONTAINER_PORT.to_string())),
        _ => None,
    }
}

fn vite_argv(executable: &str) -> Value {
    json!([
        executable,
        "--host=0.0.0.0",
        format!("--port={CONTAINER_PORT}"),
        "--strictPort"
    ])
}

fn vp_dev_argv(port: &str) -> Value {
    json!([
        "vp",
        "dev",
        "--host=0.0.0.0",
        format!("--port={port}"),
        "--strictPort",
        "--base=/__orbit/vite/"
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
                "--strictPort"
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
}
