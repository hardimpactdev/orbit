//! Process presets: a Project process whose command Orbit owns. A Project process names its
//! preset with the preset's definition command; an Instance's Process gets the command placed in
//! its container along with Orbit's development server environment projection
//! (`SystemdProcessRenderer::environmentProjection` / `development_unit.rs`).
//!
//! - `vite`: the Project's own `node_modules/.bin/vite` in the application folder, on the fixed
//!   container port 5173 under `--base=/__orbit/vite/`. Excluded from default Instances (Orbit's
//!   `servesVite`).
//! - `vp-dev`: `vp dev` on the same port under `/__orbit/vite/`. The agent resolves the bare `vp`
//!   to the runtime folder's `current/bin/vp`. Runs on both default and copy Instances. A Project
//!   process may keep a vp-dev preset it has, but a new one may name only `vite`.

use serde_json::{Map, Value, json};

pub const VITE: &str = "vite";
pub const VP_DEV: &str = "vp-dev";

/// The port a preset dev server listens on in the Instance container.
pub const CONTAINER_PORT: u16 = 5173;

/// Orbit's container development port band (`InstanceDevPorts::BridgeBand`: `5173-5199`).
pub const DEV_PORT_FIRST: u16 = 5173;
pub const DEV_PORT_LAST: u16 = 5199;

/// The Route path prefix proxied to an Instance's dev server (`DevelopmentServerEndpoint::PATH`).
pub const DEV_SERVER_PATH: &str = "/__orbit/vite";

/// Environment keys Orbit projects for development Instances and dev-server presets
/// (`SystemdProcessRenderer::environmentProjection`).
pub const DEV_SERVER_ORIGIN: &str = "DEV_SERVER_ORIGIN";
pub const VITE_APP_URL: &str = "VITE_APP_URL";
pub const ORBIT_DEV_SERVER_ORIGIN: &str = "ORBIT_DEV_SERVER_ORIGIN";
pub const ORBIT_DEV_SERVER_HOST: &str = "ORBIT_DEV_SERVER_HOST";
pub const ORBIT_DEV_SERVER_PATH: &str = "ORBIT_DEV_SERVER_PATH";
pub const ORBIT_DEV_SERVER_PORT: &str = "ORBIT_DEV_SERVER_PORT";
pub const VITE_ALLOWED_HOSTS: &str = "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS";

/// Variables systemd must unset for dev-server preset units so Vite never loads host TLS cert
/// paths from inherited environment (Orbit's `SystemdProcessRenderer.php:117`).
pub const UNSET_ENVIRONMENT: [&str; 2] = ["VITE_DEV_SERVER_CERT", "VITE_DEV_SERVER_KEY"];

/// Reserved environment keys stripped from user-provided managed environment before projection
/// (Orbit's `SystemdProcessRenderer::isReservedEnvironmentName`, lines 172-185).
pub const RESERVED_ENVIRONMENT_KEYS: [&str; 9] = [
    "PATH",
    "NODE_USE_SYSTEM_CA",
    "VITE_DEV_SERVER_CERT",
    "VITE_DEV_SERVER_KEY",
    ORBIT_DEV_SERVER_ORIGIN,
    ORBIT_DEV_SERVER_HOST,
    ORBIT_DEV_SERVER_PATH,
    ORBIT_DEV_SERVER_PORT,
    VITE_ALLOWED_HOSTS,
];

/// The placeholder a vp-dev definition names its port with; the container port replaces it.
const PORT_PLACEHOLDER: &str = "${ORBIT_DEV_SERVER_PORT}";

/// Whether `preset` names a known preset.
pub fn is_known(preset: &str) -> bool {
    preset == VITE || preset == VP_DEV
}

/// Whether `port` lies in Orbit's container development band (`5173..=5199`).
pub fn in_dev_port_band(port: u16) -> bool {
    (DEV_PORT_FIRST..=DEV_PORT_LAST).contains(&port)
}

/// The preset name recorded on a Process or Project process spec, if it is a known preset.
pub fn preset_of(spec: &Map<String, Value>) -> Option<&str> {
    spec.get("preset")
        .and_then(Value::as_str)
        .filter(|p| is_known(p))
}

/// The container dev-server port a Process serves when it uses a known dev-server preset, within
/// Orbit's container development band (`5173-5199`).
pub fn dev_server_port(spec: &Map<String, Value>) -> Option<u16> {
    preset_of(spec)
        .map(|_| CONTAINER_PORT)
        .filter(|&port| in_dev_port_band(port))
}

/// Whether a Process spec binds `port` through its `PORT` environment variable or a `--port=<port>` /
/// `--port <port>` command argument (ported from Orbit's `ContainerProcesses::devServer` and
/// `gw:route_publication/container_site.rs`). A stored `ORBIT_DEV_SERVER_PORT` binds nothing: it is reserved, so
/// [`project_environment`] drops it and sets Orbit's own value when the unit renders.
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

/// Removes Orbit's reserved keys from a user-provided environment (`SystemdProcessRenderer::isReservedEnvironmentName`).
pub fn strip_reserved(env: &mut Map<String, Value>) {
    for key in RESERVED_ENVIRONMENT_KEYS {
        env.remove(key);
    }
}

/// The keys the projection supplies to a dev-server preset unless the Process's own environment sets them. They stay the
/// Process's own, as in Orbit's `SystemdProcessRenderer` (an own value wins, even an empty one): a preset Process
/// refuses `process:update`, so its own environment is its Project process definition's.
pub const PRESET_SUPPLIED_KEYS: [&str; 2] = [DEV_SERVER_ORIGIN, VITE_APP_URL];

/// The reserved keys the projection sets on every development Process.
const PROJECTED_RESERVED_KEYS: [&str; 5] = [
    ORBIT_DEV_SERVER_ORIGIN,
    ORBIT_DEV_SERVER_HOST,
    ORBIT_DEV_SERVER_PATH,
    ORBIT_DEV_SERVER_PORT,
    VITE_ALLOWED_HOSTS,
];

/// Removes from a stored Instance Process spec the development-server environment an earlier plan stored in it, when
/// planning projected that environment instead of the unit's render: every projected reserved key, and on a preset
/// Process each [`PRESET_SUPPLIED_KEYS`] key its Project process definition's environment (`definition`) does not set.
/// Answers whether the spec changed.
pub fn remove_stored_projection(
    spec: &mut Map<String, Value>,
    definition: Option<&Map<String, Value>>,
) -> bool {
    let preset = preset_of(spec).is_some();
    let Some(env) = spec.get_mut("environment").and_then(Value::as_object_mut) else {
        return false;
    };
    let before = env.len();
    for key in PROJECTED_RESERVED_KEYS {
        env.remove(key);
    }
    if preset {
        let own = definition
            .and_then(|d| d.get("environment"))
            .and_then(Value::as_object);
        for key in PRESET_SUPPLIED_KEYS {
            if !own.is_some_and(|own| own.contains_key(key)) {
                env.remove(key);
            }
        }
    }
    env.len() != before
}

/// `https://<domain>/__orbit/vite` (`DevelopmentServerEndpoint::origin`).
pub fn dev_server_origin(domain: &str) -> String {
    format!("https://{domain}{DEV_SERVER_PATH}")
}

/// Projects Orbit's development-server environment onto a development Instance Process's
/// `environment` map (`SystemdProcessRenderer::environmentProjection` and `development_unit.rs`):
///
/// - Strips Orbit-reserved keys (`PATH`, `NODE_USE_SYSTEM_CA`, `VITE_DEV_SERVER_CERT`,
///   `VITE_DEV_SERVER_KEY`, `ORBIT_DEV_SERVER_*`, `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS`).
/// - When `route_domain` is present:
///   - Dev-server presets (`vp-dev` and `vite`): sets `DEV_SERVER_ORIGIN=https://<domain>/__orbit/vite`
///     unless the Process already sets `DEV_SERVER_ORIGIN` (own value wins, even empty).
///   - `vite`: also sets `VITE_APP_URL=https://<domain>` unless the Process already sets `VITE_APP_URL`.
///   - All development Processes: sets reserved `ORBIT_DEV_SERVER_ORIGIN`, `ORBIT_DEV_SERVER_HOST`,
///     and `ORBIT_DEV_SERVER_PATH`.
///   - Presets (`vite` and `vp-dev`): sets `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS` to the unique
///     comma-separated Route domains (`route_domain` first, then `allowed_hosts`).
///   - When `has_dev_server`: sets `ORBIT_DEV_SERVER_PORT=5173`.
/// - When `route_domain` is absent: presets still receive `ORBIT_DEV_SERVER_PORT=5173`.
pub fn project_environment(
    preset: Option<&str>,
    has_dev_server: bool,
    route_domain: Option<&str>,
    allowed_hosts: &[String],
    env: &mut Map<String, Value>,
) {
    // Strip Orbit-reserved keys first so user-supplied values (such as VITE_DEV_SERVER_CERT/KEY,
    // PATH, NODE_USE_SYSTEM_CA, or stale ORBIT_DEV_SERVER_*) never leak into the unit.
    strip_reserved(env);
    let Some(domain) = route_domain.filter(|d| !d.is_empty()) else {
        if preset.is_some() {
            env.insert(
                ORBIT_DEV_SERVER_PORT.into(),
                json!(CONTAINER_PORT.to_string()),
            );
        }
        return;
    };
    let origin = dev_server_origin(domain);
    if preset.is_some() && !env.contains_key(DEV_SERVER_ORIGIN) {
        env.insert(DEV_SERVER_ORIGIN.into(), json!(origin));
    }
    if preset == Some(VITE) && !env.contains_key(VITE_APP_URL) {
        env.insert(VITE_APP_URL.into(), json!(format!("https://{domain}")));
    }
    env.insert(ORBIT_DEV_SERVER_ORIGIN.into(), json!(origin));
    env.insert(ORBIT_DEV_SERVER_HOST.into(), json!(domain));
    env.insert(ORBIT_DEV_SERVER_PATH.into(), json!(DEV_SERVER_PATH));
    if preset.is_some() {
        let mut hosts = vec![domain.to_owned()];
        for host in allowed_hosts {
            if !host.is_empty() && !hosts.contains(host) {
                hosts.push(host.clone());
            }
        }
        env.insert(VITE_ALLOWED_HOSTS.into(), json!(hosts.join(",")));
    }
    if has_dev_server {
        env.insert(
            ORBIT_DEV_SERVER_PORT.into(),
            json!(CONTAINER_PORT.to_string()),
        );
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
        "--base=/__orbit/vite/"
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A preset row an earlier plan stored with its projection loses the projected keys its definition does not set;
    /// an own value from the definition stays, and a non-preset Process keeps its own `DEV_SERVER_ORIGIN`.
    #[test]
    fn a_stored_projection_is_removed_but_own_values_stay() {
        let baked = json!({
            "DEV_SERVER_ORIGIN": "https://old.orbit/__orbit/vite",
            "VITE_APP_URL": "https://old.orbit",
            "ORBIT_DEV_SERVER_HOST": "old.orbit",
            "ORBIT_DEV_SERVER_PORT": "5173",
            "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS": "old.orbit",
            "APP_NAME": "shop",
        });
        let mut vite = json!({"preset": VITE, "environment": baked.clone()});
        let vite = vite.as_object_mut().unwrap();
        assert!(remove_stored_projection(vite, None));
        assert_eq!(vite["environment"], json!({"APP_NAME": "shop"}));
        assert!(!remove_stored_projection(vite, None), "a clean row stays");

        let mut own = json!({"preset": VITE, "environment": baked.clone()});
        let own = own.as_object_mut().unwrap();
        let definition = json!({"environment": {"VITE_APP_URL": "https://old.orbit"}});
        assert!(remove_stored_projection(own, definition.as_object()));
        assert_eq!(
            own["environment"],
            json!({"VITE_APP_URL": "https://old.orbit", "APP_NAME": "shop"})
        );

        let mut queue = json!({"environment": baked});
        let queue = queue.as_object_mut().unwrap();
        assert!(remove_stored_projection(queue, None));
        assert_eq!(
            queue["environment"],
            json!({
                "DEV_SERVER_ORIGIN": "https://old.orbit/__orbit/vite",
                "VITE_APP_URL": "https://old.orbit",
                "APP_NAME": "shop",
            })
        );
    }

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
        assert!(in_dev_port_band(5173));
        assert!(in_dev_port_band(5199));
        assert!(!in_dev_port_band(5172));
        assert!(!in_dev_port_band(5200));
    }

    #[test]
    fn environment_projection_follows_orbit_rules() {
        // vp-dev with a Route domain and an extra Route host.
        let mut vp_env = Map::from_iter([
            ("ORBIT_DEV_SERVER_HOST".into(), json!("spoofed")),
            ("CUSTOM".into(), json!("keep")),
        ]);
        project_environment(
            Some(VP_DEV),
            true,
            Some("nckrtl.orbit"),
            &["nckrtl.orbit".into(), "alt.nckrtl.orbit".into()],
            &mut vp_env,
        );
        assert_eq!(
            vp_env["DEV_SERVER_ORIGIN"],
            "https://nckrtl.orbit/__orbit/vite"
        );
        assert_eq!(
            vp_env["ORBIT_DEV_SERVER_ORIGIN"],
            "https://nckrtl.orbit/__orbit/vite"
        );
        assert_eq!(vp_env["ORBIT_DEV_SERVER_HOST"], "nckrtl.orbit");
        assert_eq!(vp_env["ORBIT_DEV_SERVER_PATH"], "/__orbit/vite");
        assert_eq!(vp_env["ORBIT_DEV_SERVER_PORT"], "5173");
        assert_eq!(
            vp_env["__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"],
            "nckrtl.orbit,alt.nckrtl.orbit"
        );
        assert_eq!(vp_env["CUSTOM"], "keep");

        // Own DEV_SERVER_ORIGIN / VITE_APP_URL wins (even empty).
        let mut own_vp = Map::from_iter([(DEV_SERVER_ORIGIN.into(), json!(""))]);
        project_environment(Some(VP_DEV), true, Some("a.orbit"), &[], &mut own_vp);
        assert_eq!(own_vp[DEV_SERVER_ORIGIN], "");

        let mut own_vite = Map::from_iter([(VITE_APP_URL.into(), json!("https://custom.test"))]);
        project_environment(Some(VITE), true, Some("a.orbit"), &[], &mut own_vite);
        assert_eq!(own_vite[VITE_APP_URL], "https://custom.test");
        assert_eq!(own_vite[DEV_SERVER_ORIGIN], "https://a.orbit/__orbit/vite");
        assert_eq!(own_vite[ORBIT_DEV_SERVER_PORT], "5173");

        // Without a Route domain, both vp-dev and vite still get ORBIT_DEV_SERVER_PORT.
        let mut no_route = Map::new();
        project_environment(Some(VP_DEV), true, None, &[], &mut no_route);
        assert_eq!(
            no_route,
            Map::from_iter([(ORBIT_DEV_SERVER_PORT.into(), json!("5173"))])
        );
        let mut no_route_vite = Map::new();
        project_environment(Some(VITE), true, None, &[], &mut no_route_vite);
        assert_eq!(
            no_route_vite,
            Map::from_iter([(ORBIT_DEV_SERVER_PORT.into(), json!("5173"))])
        );
    }
}
