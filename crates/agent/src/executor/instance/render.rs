//! What the agent writes into an Instance container, as pure functions: FrankenPHP's configuration and unit, the units of
//! the Project processes (Orbit's `InstanceContainer::units`, `webConfig` and `SystemdProcessRenderer`), and the merged
//! `.env`.

use std::collections::BTreeMap;

use serde::Deserialize;

/// FrankenPHP's port in the container (Orbit's `InstanceContainer::WebPort`).
pub const WEB_PORT: u16 = 8080;
/// The app account that runs FrankenPHP and the Processes, and its home.
pub const APP_USER: &str = "www-data";
pub const APP_HOME: &str = "/var/www";

const CADDYFILE: &str = include_str!("../../../../../node/instances/frankenphp.Caddyfile");

/// Names inside a container, from the agent's prefix.
pub struct Names<'a> {
    pub prefix: &'a str,
    /// The container's `PATH`, the runtime folder's PHP and programs first.
    pub path: &'a str,
    /// The runtime folder's PHP `bin`, which holds `frankenphp`.
    pub php_bin: &'a str,
}

impl Names<'_> {
    pub fn web_unit(&self) -> String {
        format!("{}-frankenphp.service", self.prefix)
    }

    pub fn web_config(&self) -> String {
        format!("/etc/{}/frankenphp.Caddyfile", self.prefix)
    }

    /// Every Process unit starts with this.
    pub fn process_unit_prefix(&self) -> String {
        format!("{}-process-", self.prefix)
    }

    pub fn process_unit(&self, p: &Process) -> String {
        format!("{}{}-{}.service", self.process_unit_prefix(), p.id, p.name)
    }

    pub fn process_env(&self, p: &Process) -> String {
        format!("/etc/{}/processes/{}.env", self.prefix, p.id)
    }
}

/// The web server's settings: the web root and the application folder FrankenPHP starts in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    pub root: String,
    pub application: String,
}

/// One development Project process, as the Gateway sends it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Process {
    pub id: String,
    pub name: String,
    pub command: Vec<String>,
    pub working_directory: String,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub environment_file: Option<String>,
    #[serde(default)]
    pub restart_policy: Option<String>,
}

impl Process {
    /// Names, paths and values that cannot break a unit line or name another unit.
    pub fn check(&self) -> Result<(), String> {
        let token = |s: &str| {
            !s.is_empty()
                && s.len() <= 63
                && s.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        };
        if !token(&self.id) || !token(&self.name) {
            return Err(format!(
                "process {}: id and name must be lowercase tokens",
                self.name
            ));
        }
        let line = |s: &str| !s.contains(['\n', '\r', '\0']);
        let absolute = |s: &str| s.starts_with('/') && line(s) && !s.split('/').any(|p| p == "..");
        if !absolute(&self.working_directory)
            || self
                .environment_file
                .as_deref()
                .is_some_and(|f| !absolute(f))
            || self.command.is_empty()
            || !self.command.iter().all(|a| line(a))
            || !self.environment.iter().all(|(k, v)| {
                line(v)
                    && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && !k.is_empty()
            })
        {
            return Err(format!("process {}: invalid specification", self.name));
        }
        Ok(())
    }
}

/// FrankenPHP's configuration: Orbit's template, trusting only the bridge address the node's Caddy comes from.
pub fn web_config(web: &Web, proxy: &str) -> String {
    let root = web.root.replace('\\', "\\\\").replace('"', "\\\"");
    CADDYFILE
        .replace("__ORBIT_PROXY__", proxy)
        .replace("__ORBIT_PORT__", &WEB_PORT.to_string())
        .replace("__ORBIT_ROOT__", &root)
}

pub fn web_unit(n: &Names, web: &Web) -> String {
    format!(
        "# Managed by Orbit.
[Unit]
Description=FrankenPHP
After=network.target

[Service]
Type=simple
User={APP_USER}
Group={APP_USER}
UMask=0007
WorkingDirectory={app}
Environment=HOME={APP_HOME}
Environment=PATH={path}
ExecStart={php_bin}/frankenphp run --config {config} --adapter caddyfile
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
",
        app = web.application,
        path = n.path,
        php_bin = n.php_bin,
        config = n.web_config(),
    )
}

/// A Process unit, as Orbit renders one in an Instance container: the app account, the container's `PATH`, the values
/// in their own environment file. `command` is the argv with its program resolved.
pub fn process_unit(n: &Names, p: &Process, command: &[String]) -> String {
    let mut lines = vec![
        "[Unit]".to_owned(),
        format!("Description=Orbit process {}", p.name),
        format!("X-Orbit-Process-ID={}", p.id),
        "After=network.target".into(),
        String::new(),
        "[Service]".into(),
        "Type=simple".into(),
        format!("User={APP_USER}"),
        format!("Group={APP_USER}"),
        "UMask=0007".into(),
        format!("WorkingDirectory={}", p.working_directory),
        format!("Environment=HOME={APP_HOME}"),
        format!("Environment=PATH={}", n.path),
        "Environment=NODE_USE_SYSTEM_CA=1".into(),
    ];
    if let Some(file) = &p.environment_file {
        lines.push(format!("EnvironmentFile=-{file}"));
    }
    if !p.environment.is_empty() {
        lines.push(format!("EnvironmentFile={}", n.process_env(p)));
    }
    lines.push(format!(
        "ExecStart={}",
        command
            .iter()
            .map(|a| quote(a))
            .collect::<Vec<_>>()
            .join(" ")
    ));
    lines.push(format!("Restart={}", restart(p.restart_policy.as_deref())));
    lines.extend([
        "RestartSec=2".into(),
        String::new(),
        "[Install]".into(),
        "WantedBy=multi-user.target".into(),
        String::new(),
    ]);
    lines.join("\n")
}

/// The environment file of a Process: its values, quoted for systemd. The values are secrets.
pub fn process_env(p: &Process) -> String {
    let mut out = format!("# Orbit Process {}\n", p.id);
    for (k, v) in &p.environment {
        out.push_str(&format!(
            "{k}=\"{}\"\n",
            v.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    out
}

fn restart(policy: Option<&str>) -> &'static str {
    match policy {
        Some("never") => "no",
        Some("on-failure") => "on-failure",
        _ => "always",
    }
}

/// One argument of `ExecStart`: quoted when it holds a space or a quote, with systemd's `$` and `%` escaped.
fn quote(arg: &str) -> String {
    let escaped = arg
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "$$")
        .replace('%', "%%");
    if escaped.is_empty() || escaped.contains([' ', '\t', '"', '\'', ';']) {
        format!("\"{escaped}\"")
    } else {
        escaped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Names<'static> {
        Names {
            prefix: "orbit-omega",
            path: "/opt/rt/current/php/8.5/bin:/usr/bin",
            php_bin: "/opt/rt/current/php/8.5/bin",
        }
    }

    fn process() -> Process {
        Process {
            id: "p1".into(),
            name: "queue".into(),
            command: vec!["php".into(), "artisan".into(), "queue:work".into()],
            working_directory: "/srv/workspace".into(),
            environment: BTreeMap::from([("A".into(), "x \"y\"".into())]),
            environment_file: Some("/srv/workspace/.env".into()),
            restart_policy: Some("on-failure".into()),
        }
    }

    #[test]
    fn web_config_fills_orbit_template() {
        let web = Web {
            root: "/srv/workspace/public".into(),
            application: "/srv/workspace".into(),
        };
        let c = web_config(&web, "10.253.0.1");
        assert!(c.contains("trusted_proxies static 10.253.0.1/32"));
        assert!(c.contains(":8080 {"));
        assert!(c.contains("root * \"/srv/workspace/public\""));
        assert!(!c.contains("__ORBIT_"));
        let u = web_unit(&names(), &web);
        assert!(u.contains("ExecStart=/opt/rt/current/php/8.5/bin/frankenphp run --config /etc/orbit-omega/frankenphp.Caddyfile --adapter caddyfile"));
        assert!(u.contains("User=www-data\n"));
    }

    #[test]
    fn process_units_keep_values_in_their_file() {
        let n = names();
        let p = process();
        assert_eq!(n.process_unit(&p), "orbit-omega-process-p1-queue.service");
        let cmd = vec![
            "/opt/rt/php".into(),
            "artisan".into(),
            "a b".into(),
            "$X%".into(),
        ];
        let u = process_unit(&n, &p, &cmd);
        assert!(
            u.contains("ExecStart=/opt/rt/php artisan \"a b\" $$X%%\n"),
            "{u}"
        );
        assert!(u.contains("EnvironmentFile=-/srv/workspace/.env\nEnvironmentFile=/etc/orbit-omega/processes/p1.env\n"));
        assert!(u.contains("Restart=on-failure\n"));
        assert!(!u.contains("x \\\"y\\\""));
        assert_eq!(process_env(&p), "# Orbit Process p1\nA=\"x \\\"y\\\"\"\n");
    }

    #[test]
    fn process_check_refuses_line_breaks_and_relative_paths() {
        let mut p = process();
        assert!(p.check().is_ok());
        p.command[1] = "a\nb".into();
        assert!(p.check().is_err());
        let mut p = process();
        p.working_directory = "srv".into();
        assert!(p.check().is_err());
        let mut p = process();
        p.name = "Q".into();
        assert!(p.check().is_err());
    }
}
