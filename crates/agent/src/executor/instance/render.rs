//! What the agent writes into an Instance container, as pure functions: FrankenPHP's configuration and unit (Orbit's
//! `InstanceContainer::units` and `webConfig`). The Instance's Processes render as every Process does
//! (`processes::render`).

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
}

/// The web server's settings: the web root and the application folder FrankenPHP starts in.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Web {
    pub root: String,
    pub application: String,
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
}
