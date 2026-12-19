//! What the agent writes into an Instance container, as pure functions: FrankenPHP's configuration and unit (Orbit's
//! `InstanceContainer::units` and `webConfig`). The Instance's Processes render as every Process does
//! (`processes::render`).

use serde::Deserialize;

/// FrankenPHP's port in the container (Orbit's `InstanceContainer::WebPort`).
pub const WEB_PORT: u16 = 8080;
/// The app account that runs FrankenPHP and the Processes, and its home.
pub const APP_USER: &str = "www-data";
pub const APP_HOME: &str = "/var/www";

const CADDYFILE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/instances/frankenphp.Caddyfile"
));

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

/// The web server's settings: the web root and the application folder FrankenPHP starts in. A development Instance
/// without a web root is a frontend app: FrankenPHP serves it from its dev server.
#[derive(Debug, Clone, Deserialize)]
pub struct Web {
    #[serde(default)]
    pub root: Option<String>,
    pub application: String,
}

/// Which container FrankenPHP serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A development container: `/__orbit/vite` goes to the dev server on [`DEV_SERVER_PORT`].
    Development,
    /// A production release: PHP only.
    Production,
}

/// The port a dev-server preset (`vite`, `vp-dev`) listens on in the container.
pub const DEV_SERVER_PORT: u16 = 5173;

/// The same-origin path FrankenPHP proxies to the dev server; the presets run under `--base=/__orbit/vite/`.
pub const DEV_SERVER_PATH: &str = "/__orbit/vite";

/// FrankenPHP's configuration: Orbit's template, trusting only the bridge address the node's Caddy comes from. A
/// development container proxies `/__orbit/vite*` to its dev server on loopback, with `Host: localhost:5173` so Vite
/// accepts the request whatever domain the Route has; a frontend app (no web root) sends every path there.
pub fn web_config(web: &Web, proxy: &str, mode: Mode) -> Result<String, String> {
    let mut site = String::new();
    if mode == Mode::Development {
        site.push_str(&format!(
            "    handle {DEV_SERVER_PATH}* {{\n{}    }}\n",
            dev_server_proxy("        ")
        ));
    }
    match (&web.root, mode) {
        (Some(root), _) => {
            let root = root.replace('\\', "\\\\").replace('"', "\\\"");
            let assets = if mode == Mode::Production {
                PROD_ASSET_CACHE_HEADERS
            } else {
                ""
            };
            site.push_str(
                &PHP_SITE
                    .replace("__ORBIT_PROXY__", proxy)
                    .replace("__ORBIT_ROOT__", &root)
                    .replace("__ORBIT_ASSET_HEADERS__", assets),
            );
        }
        (None, Mode::Development) => {
            site.push_str(&format!(
                "    handle {{\n{}    }}\n",
                dev_server_proxy("        ")
            ));
        }
        (None, Mode::Production) => {
            return Err("params.web.root: a production release serves a web root".into());
        }
    }
    Ok(CADDYFILE
        .replace("__ORBIT_PROXY__", proxy)
        .replace("__ORBIT_PORT__", &WEB_PORT.to_string())
        .replace(
            "__ORBIT_METRICS_PORT__",
            &orbit_proto::rpc::FRANKENPHP_METRICS_PORT.to_string(),
        )
        .replace("__ORBIT_SITE__", &site))
}

/// Default static-asset cache headers emitted only in production containers, only for files that
/// exist under the web root, and only when the response does not already carry `Cache-Control`.
const PROD_ASSET_CACHE_HEADERS: &str = r#"    @vite_assets {
        path /build/assets/*
        file
    }
    header @vite_assets ?Cache-Control "public, max-age=31536000, immutable"
    @static_assets {
        not path /build/assets/*
        path *.css *.js *.mjs *.ico *.png *.jpg *.jpeg *.gif *.webp *.avif *.svg *.woff *.woff2 *.ttf *.otf
        file
    }
    header @static_assets ?Cache-Control "public, max-age=86400"
"#;

/// The PHP app: HTTPS facts for a request the node's Caddy forwarded, PHP for everything.
const PHP_SITE: &str = r#"    root * "__ORBIT_ROOT__"
__ORBIT_ASSET_HEADERS__    @node_https {
        remote_ip __ORBIT_PROXY__/32
        header X-Forwarded-Proto https
    }
    handle @node_https {
        php_server {
            env HTTPS on
            env REQUEST_SCHEME https
            env SERVER_PORT 443
            env REMOTE_ADDR {client_ip}
        }
    }
    handle {
        php_server
    }
"#;

/// A `reverse_proxy` to the dev server, indented by `indent`.
fn dev_server_proxy(indent: &str) -> String {
    format!(
        "{indent}reverse_proxy 127.0.0.1:{DEV_SERVER_PORT} {{\n{indent}    header_up Host localhost:{DEV_SERVER_PORT}\n{indent}}}\n"
    )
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
            prefix: "orbit-alt",
            path: "/opt/rt/current/php/8.5/bin:/usr/bin",
            php_bin: "/opt/rt/current/php/8.5/bin",
        }
    }

    fn php() -> Web {
        Web {
            root: Some("/srv/workspace/public".into()),
            application: "/srv/workspace".into(),
        }
    }

    fn frontend() -> Web {
        Web {
            root: None,
            application: "/srv/workspace".into(),
        }
    }

    const VITE_BLOCK: &str = "    handle /__orbit/vite* {
        reverse_proxy 127.0.0.1:5173 {
            header_up Host localhost:5173
        }
    }
";

    /// Vite's HMR client opens `wss://<domain>/__orbit/vite/` (the preset's `--base`). `reverse_proxy` forwards a
    /// websocket upgrade as is, so the dev server block must match that path and keep `Connection`, `Upgrade` and the
    /// `Sec-WebSocket-*` headers, and nothing may answer the path before it.
    fn assert_hmr_upgrade_passes(c: &str) {
        // The presets' `--base=/__orbit/vite/` (`vite_runs_the_projects_own_vite`).
        assert_eq!(DEV_SERVER_PATH, "/__orbit/vite");
        let block = c
            .find("handle /__orbit/vite*")
            .expect("the dev server block");
        assert!(
            c[..block]
                .lines()
                .all(|l| !l.trim_start().starts_with("handle")),
            "nothing answers /__orbit/vite/ before the dev server: {c}"
        );
        for removed in [
            "header_up -Connection",
            "header_up -Upgrade",
            "header_up -Sec-WebSocket",
        ] {
            assert!(!c.contains(removed), "{removed}: {c}");
        }
    }

    #[test]
    fn a_development_container_proxies_the_dev_server_path() {
        let c = web_config(&php(), "10.253.0.1", Mode::Development).unwrap();
        assert!(c.contains("trusted_proxies static 10.253.0.1/32"));
        assert!(c.contains("remote_ip 10.253.0.1/32"));
        assert!(c.contains(":8080 {"));
        assert!(c.contains("root * \"/srv/workspace/public\""));
        assert!(c.contains(VITE_BLOCK), "{c}");
        // The dev server path comes before PHP, so Laravel never sees it.
        assert!(c.find("/__orbit/vite*").unwrap() < c.find("php_server").unwrap());
        assert_hmr_upgrade_passes(&c);
        assert!(!c.contains("__ORBIT_"));
        assert!(
            !c.contains("immutable"),
            "dev mode must not cache assets: {c}"
        );
        let u = web_unit(&names(), &php());
        assert!(u.contains("ExecStart=/opt/rt/current/php/8.5/bin/frankenphp run --config /etc/orbit-alt/frankenphp.Caddyfile --adapter caddyfile"));
        assert!(u.contains("User=www-data\n"));
    }

    #[test]
    fn a_frontend_app_goes_to_its_dev_server_and_production_serves_php_only() {
        let c = web_config(&frontend(), "10.253.0.1", Mode::Development).unwrap();
        assert!(c.contains(VITE_BLOCK));
        assert!(c.contains(
            "    handle {
        reverse_proxy 127.0.0.1:5173 {
            header_up Host localhost:5173
        }
    }
"
        ));
        assert!(!c.contains("php_server") && !c.contains("root *"), "{c}");
        assert_hmr_upgrade_passes(&c);

        let prod = web_config(&php(), "10.253.0.1", Mode::Production).unwrap();
        assert!(
            !prod.contains("5173") && !prod.contains("__orbit"),
            "{prod}"
        );
        assert!(prod.contains("php_server"));
        assert!(
            prod.contains(
                "header @vite_assets ?Cache-Control \"public, max-age=31536000, immutable\""
            ),
            "{prod}"
        );
        assert!(
            prod.contains("header @static_assets ?Cache-Control \"public, max-age=86400\""),
            "{prod}"
        );
        assert!(web_config(&frontend(), "10.253.0.1", Mode::Production).is_err());
    }

    /// FrankenPHP accepts every rendered configuration (`frankenphp adapt`). Runs where `ORBIT_TEST_FRANKENPHP` names a
    /// FrankenPHP binary, such as a node's `/opt/<prefix>-runtime/current/php/8.5/bin/frankenphp`.
    #[test]
    #[ignore = "requires ORBIT_TEST_FRANKENPHP"]
    fn frankenphp_adapts_every_rendered_configuration() {
        let binary = std::env::var("ORBIT_TEST_FRANKENPHP")
            .expect("set ORBIT_TEST_FRANKENPHP to the test binary");
        let dir = tempfile::tempdir().unwrap();
        for (label, web, mode) in [
            ("dev", php(), Mode::Development),
            ("frontend", frontend(), Mode::Development),
            ("prod", php(), Mode::Production),
        ] {
            let path = dir.path().join(format!("{label}.Caddyfile"));
            std::fs::write(&path, web_config(&web, "10.253.0.1", mode).unwrap()).unwrap();
            let out = std::process::Command::new(&binary)
                .args(["adapt", "--adapter", "caddyfile", "--config"])
                .arg(&path)
                .env_clear()
                .env("HOME", dir.path())
                .env("XDG_DATA_HOME", dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            let text = json.to_string();
            assert_eq!(
                text.contains("\"Host\":[\"localhost:5173\"]"),
                mode == Mode::Development,
                "{label}: {text}"
            );
            assert_eq!(text.contains("127.0.0.1:5173"), mode == Mode::Development);
        }
    }
}
