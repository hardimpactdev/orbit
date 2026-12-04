//! Placement and systemd file projection for ordinary Node Processes.
use std::collections::{BTreeMap, BTreeSet};

use laravel::{axum::http::StatusCode, db::AnyTransaction};
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::activity_http::{Answer, error};

#[derive(laravel::db::FromRow)]
struct Node {
    name: String,
    platform: String,
    status: String,
    wireguard_ip: Option<String>,
    user: String,
}

pub struct Placement {
    pub user: String,
    pub directory: String,
}

pub async fn resolve(
    tx: &mut AnyTransaction<'_>,
    node_id: i64,
) -> laravel::Result<Result<Placement, Answer>> {
    let node = tx
        .query("select name, platform, status, wireguard_ip, user from nodes where id = ?")
        .bind(node_id)
        .select_one_as::<Node>()
        .await?;
    let Some(node) = node else {
        return Ok(Err(error(
            StatusCode::NOT_FOUND,
            "resource.not_found",
            "The requested resource was not found.",
            json!({}),
        )));
    };
    if node.platform != "linux" {
        return Ok(Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "process.platform_unsupported",
            &format!(
                "Processes are not supported on [{}] nodes yet.",
                node.platform
            ),
            json!({}),
        )));
    }
    if node.status != "active" || node.wireguard_ip.as_deref().is_none_or(str::is_empty) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "process.target_inactive",
            &format!("Node [{}] is not active.", node.name),
            json!({}),
        )));
    }
    if !valid_user(&node.user) {
        return Ok(Err(error(
            StatusCode::CONFLICT,
            "process.target_unavailable",
            &format!("Node [{}] has no valid Process placement.", node.name),
            json!({}),
        )));
    }
    Ok(Ok(Placement {
        directory: format!("/home/{}", node.user),
        user: node.user,
    }))
}

pub struct Unit<'a> {
    pub id: i64,
    pub name: &'a str,
    pub working_directory: Option<&'a str>,
    pub user: Option<&'a str>,
    pub command: &'a [String],
    pub environment: &'a BTreeMap<String, String>,
    pub required_mount_paths: &'a [String],
    pub restart_policy: &'a str,
    /// The Gateway's longest configured Horizon job timeout plus 30 seconds.
    pub horizon_drain_seconds: u64,
}

pub struct Files {
    pub service: String,
    pub content: String,
    pub environment: Option<(String, String)>,
}

pub struct InstanceUnit<'a> {
    pub layout: &'a super::instance_layout::Layout<'a>,
    pub route_domain: Option<&'a str>,
    pub vite_port: Option<u16>,
    pub ssr_port: Option<u16>,
    /// Account home from the matching managed account record.
    pub account_home: Option<&'a str>,
    /// The project runtime PATH, required for units inside an Instance container.
    pub container_path: Option<&'a str>,
}

pub fn render(unit: &Unit<'_>, placement: &Placement) -> laravel::Result<Files> {
    render_unit(unit, &placement.user, &placement.directory, None)
}

/// Render an ordinary Instance systemd Process after its command has been
/// resolved for the target runtime.
pub fn render_instance(unit: &Unit<'_>, placement: &InstanceUnit<'_>) -> laravel::Result<Files> {
    render_unit(
        unit,
        placement.layout.user,
        &placement.layout.directory,
        Some(placement),
    )
}

fn render_unit(
    unit: &Unit<'_>,
    default_user: &str,
    default_directory: &str,
    instance: Option<&InstanceUnit<'_>>,
) -> laravel::Result<Files> {
    let invalid = || laravel::abort_with(422, "process.installation_input_invalid");
    let service = super::service_name(unit.id, unit.name).ok_or_else(invalid)?;
    let user = unit.user.unwrap_or(default_user);
    let container = instance.is_some_and(|instance| instance.layout.container.is_some());
    if !valid_user(user)
        || unit.user == Some("root")
        || (instance.is_some() && unit.user.is_some())
        || unit
            .command
            .first()
            .is_none_or(|command| !command.starts_with('/'))
        || unit
            .command
            .iter()
            .any(|arg| arg.contains(['\0', '\r', '\n']))
        || unit.required_mount_paths.len() > 64
        || unit
            .required_mount_paths
            .iter()
            .collect::<BTreeSet<_>>()
            .len()
            != unit.required_mount_paths.len()
        || !unit
            .required_mount_paths
            .iter()
            .all(|path| valid_mount(path))
    {
        return Err(invalid());
    }
    let restart = match unit.restart_policy {
        "never" => "no",
        "on-failure" => "on-failure",
        "always" | "unless-stopped" => "always",
        _ => return Err(invalid()),
    };
    let mut environment_content = format!("# Orbit Process {}\n", unit.id);
    let mut has_environment = false;
    for (name, value) in unit.environment {
        if !environment_key(name) || value.contains(['\0', '\r', '\n']) {
            return Err(invalid());
        }
        if matches!(
            name.as_str(),
            "PATH"
                | "NODE_USE_SYSTEM_CA"
                | "VITE_DEV_SERVER_CERT"
                | "VITE_DEV_SERVER_KEY"
                | "ORBIT_DEV_SERVER_ORIGIN"
                | "ORBIT_DEV_SERVER_HOST"
                | "ORBIT_DEV_SERVER_PATH"
                | "ORBIT_DEV_SERVER_PORT"
                | "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS"
        ) || (instance.is_some_and(|instance| instance.ssr_port.is_some())
            && matches!(name.as_str(), "ORBIT_SSR_PORT" | "INERTIA_SSR_URL"))
        {
            continue;
        }
        has_environment = true;
        environment_content.push_str(&format!(
            "{name}=\"{}\"\n",
            value.replace('\\', "\\\\").replace('"', "\\\"")
        ));
    }
    let environment = has_environment.then(|| {
        let hash = hex::encode(Sha256::digest(environment_content.as_bytes()));
        (
            format!("/etc/orbit/processes/{}/{hash}.env", unit.id),
            environment_content,
        )
    });

    let mut content = format!(
        "[Unit]\nDescription=Orbit process {}\nX-Orbit-Process-ID={}\n",
        unit.name, unit.id
    );
    content.push_str(if container {
        "After=network.target\n"
    } else {
        "After=network-online.target\nWants=network-online.target\n"
    });
    if !unit.required_mount_paths.is_empty() {
        let mounts = unit
            .required_mount_paths
            .iter()
            .map(|path| directive_path(path))
            .collect::<Vec<_>>()
            .join(" ");
        content.push_str(&format!("RequiresMountsFor={mounts}\n"));
    }
    let directory = directive_path(unit.working_directory.unwrap_or(default_directory));
    content.push_str(&format!("\n[Service]\nType=simple\nUser={user}\n"));
    if container {
        content.push_str(&format!("Group={user}\nUMask=0007\n"));
    }
    content.push_str(&format!("WorkingDirectory={directory}\n"));
    if let Some(instance) = instance.filter(|_| container) {
        let home = if user == "orbit" {
            "/home/orbit"
        } else {
            "/var/www"
        };
        let path = instance
            .container_path
            .filter(|value| !value.contains(['\0', '\r', '\n']))
            .ok_or_else(invalid)?;
        content.push_str(&format!(
            "Environment=HOME={home}\nEnvironment=PATH={path}\n"
        ));
    } else {
        content.push_str(
            "Environment=PATH=/usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin\n",
        );
    }
    content.push_str("Environment=NODE_USE_SYSTEM_CA=1\n");
    if let Some(instance) = instance {
        content.push_str(&format!(
            "EnvironmentFile=-{}\n",
            directive_path(&instance.layout.environment_file)
        ));
    }
    if let Some((path, _)) = &environment {
        content.push_str(&format!("EnvironmentFile={path}\n"));
    }
    let projected = instance
        .map(project_environment)
        .transpose()?
        .unwrap_or_default();
    for (name, value) in &projected {
        content.push_str(&format!("Environment={name}={}\n", directive_path(value)));
    }
    let prefix = (!projected.is_empty())
        .then_some("/usr/bin/env".to_owned())
        .into_iter()
        .chain(
            projected
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
    let command = prefix
        .chain(unit.command.iter().cloned())
        .map(|arg| quote_argument(&arg))
        .collect::<Vec<_>>()
        .join(" ");
    content.push_str(&format!(
        "ExecStart={command}\nRestart={restart}\nRestartSec=2\n"
    ));
    if let [_, artisan, horizon, ..] = unit.command
        && instance.is_none()
        && artisan == "artisan"
        && horizon == "horizon"
    {
        content.push_str(&format!(
            "KillMode=mixed\nKillSignal=SIGTERM\nSendSIGKILL=no\nTimeoutStopSec={}\n",
            unit.horizon_drain_seconds
        ));
        content.push_str("ExecStop=-+/bin/sh -c '[ \"$$(/usr/bin/systemctl is-system-running)\" != stopping ] || exec /usr/bin/systemctl kill --kill-whom=all --signal=SIGKILL %n'\n");
    }
    content.push_str("\n[Install]\nWantedBy=multi-user.target\n");
    Ok(Files {
        service,
        content,
        environment,
    })
}

fn project_environment(
    instance: &InstanceUnit<'_>,
) -> laravel::Result<Vec<(&'static str, String)>> {
    let invalid = || laravel::abort_with(422, "process.installation_input_invalid");
    let mut values = Vec::new();
    if let Some(domain) = instance.route_domain {
        if !crate::route_engine::valid_domain(domain) {
            return Err(invalid());
        }
        values.extend([
            (
                "ORBIT_DEV_SERVER_ORIGIN",
                format!("https://{domain}/__orbit/vite"),
            ),
            ("ORBIT_DEV_SERVER_HOST", domain.to_owned()),
            ("ORBIT_DEV_SERVER_PATH", "/__orbit/vite".to_owned()),
        ]);
        if let Some(port) = instance.vite_port {
            values.push(("ORBIT_DEV_SERVER_PORT", port.to_string()));
        }
    }
    if let Some(port) = instance.ssr_port {
        values.extend([
            ("ORBIT_SSR_PORT", port.to_string()),
            ("INERTIA_SSR_URL", format!("http://127.0.0.1:{port}")),
        ]);
    }
    if let Some(scope) = &instance.layout.certificate_scope {
        let home = instance
            .account_home
            .filter(|path| path.starts_with('/') && !path.contains(['\0', '\r', '\n']))
            .ok_or_else(invalid)?;
        let base = format!(
            "{}/.orbit/certificates/{scope}/current",
            home.trim_end_matches('/')
        );
        values.extend([
            ("VITE_DEV_SERVER_CERT", format!("{base}/cert.pem")),
            ("VITE_DEV_SERVER_KEY", format!("{base}/key.pem")),
        ]);
    }
    Ok(values)
}

pub(super) fn valid_user(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
        && name.len() <= 32
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
}

fn valid_mount(path: &str) -> bool {
    path == "/"
        || path.strip_prefix('/').is_some_and(|rest| {
            path.len() <= 4096
                && !path.bytes().any(|byte| byte.is_ascii_control())
                && rest
                    .split('/')
                    .all(|segment| !matches!(segment, "" | "." | ".."))
        })
}

fn environment_key(name: &str) -> bool {
    name.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn directive_path(path: &str) -> String {
    use std::fmt::Write as _;
    let mut escaped = String::new();
    for ch in path.chars() {
        match ch {
            '%' => escaped.push_str("%%"),
            '\0'..=' ' | '"' | '\'' | '$' | '\\' | '\u{7f}' => {
                let _ = write!(escaped, "\\x{:02x}", ch as u32);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn quote_argument(argument: &str) -> String {
    format!(
        "\"{}\"",
        argument
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('$', "$$")
            .replace('%', "%%")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn applies_the_node_placement_rules_to_stored_nodes() -> laravel::Result<()> {
        let database = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", database.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = crate::activity_http::gateway_db()?;
            db.query("create table nodes (id integer primary key, name text, platform text,
                    status text, wireguard_ip text, user text)")
                .statement().await?;
            db.query("insert into nodes values
                (1, 'ready', 'linux', 'active', '10.45.0.2', 'orbit-node'),
                (2, 'unmanaged', 'linux', 'active', null, 'orbit'),
                (3, 'unsupported', 'darwin', 'active', '10.45.0.3', 'orbit'),
                (4, 'bad-account', 'linux', 'active', '10.45.0.4', '../orbit')")
                .statement().await?;
            let mut tx = db.begin().await?;
            let placement = resolve(&mut tx, 1).await?.expect("available Node");
            assert_eq!(placement.user, "orbit-node");
            assert_eq!(placement.directory, "/home/orbit-node");
            for (id, status, code) in [
                (2, StatusCode::CONFLICT, "process.target_inactive"),
                (3, StatusCode::UNPROCESSABLE_ENTITY, "process.platform_unsupported"),
                (4, StatusCode::CONFLICT, "process.target_unavailable"),
                (5, StatusCode::NOT_FOUND, "resource.not_found"),
            ] {
                let result = resolve(&mut tx, id).await?;
                assert!(matches!(result, Err((actual, _, Some(error))) if actual == status && error == code));
            }
            Ok(())
        })
        .await
    }

    #[test]
    fn renders_ordinary_instance_with_the_php_environment_projection() -> laravel::Result<()> {
        use crate::process_admission::instance_layout::{Placement as InstancePlacement, project};
        let layout = project(
            7,
            InstancePlacement::DevelopmentCheckout {
                checkout: "/srv/checkout",
                user: "orbit",
                laravel: true,
            },
            Some("app/public"),
        )?;
        let instance = InstanceUnit {
            layout: &layout,
            route_domain: Some("app.example.test"),
            vite_port: Some(5173),
            ssr_port: Some(10100),
            account_home: Some("/home/orbit"),
            container_path: None,
        };
        let unit = Unit {
            id: 8,
            name: "instance-worker",
            working_directory: None,
            user: None,
            command: &["/bin/echo".into(), "$literal".into()],
            environment: &BTreeMap::from([
                ("ORBIT_SSR_PORT".into(), "111".into()),
                ("FIXTURE".into(), "value".into()),
            ]),
            required_mount_paths: &[],
            restart_policy: "always",
            horizon_drain_seconds: 1730,
        };
        let files = render_instance(&unit, &instance)?;
        assert_eq!(
            hex::encode(Sha256::digest(files.content.as_bytes())),
            "c2f017f0b75e8a51a68c8d17fcc94d7d85958d1b71f64f6c35f0b5e5b846173d"
        );
        let (_, environment) = files.environment.expect("managed variables");
        assert_eq!(
            hex::encode(Sha256::digest(environment.as_bytes())),
            "1752641490aae78404999c765ec5a1231e2179b6a3a8da9e74c4e67f8ec73905"
        );
        Ok(())
    }

    #[test]
    fn renders_node_unit_and_managed_environment() -> laravel::Result<()> {
        let placement = Placement {
            user: "orbit".into(),
            directory: "/home/orbit".into(),
        };
        let mut unit = Unit {
            id: 8,
            name: "test-worker",
            working_directory: Some("/srv/work directory"),
            user: None,
            command: &["/bin/echo".into(), "$literal%".into()],
            environment: &BTreeMap::from([
                ("DATA".into(), r#"a"b\c"#.into()),
                ("PATH".into(), "/ignored".into()),
            ]),
            required_mount_paths: &["/srv/work directory".into()],
            restart_policy: "unless-stopped",
            horizon_drain_seconds: 1730,
        };
        let files = render(&unit, &placement)?;
        let (path, env) = files.environment.expect("managed environment");
        assert_eq!(env, "# Orbit Process 8\nDATA=\"a\\\"b\\\\c\"\n");
        assert_eq!(files.service, "orbit-process-8-test-worker.service");
        assert_eq!(
            path,
            "/etc/orbit/processes/8/4a3f5cc337888e7210d1b52a61e861127076c1a4ac465163f707f7eadf2a899e.env"
        );
        // SystemdProcessRenderer output from the corresponding PHP Process and Node fixture.
        assert_eq!(
            hex::encode(Sha256::digest(files.content.as_bytes())),
            "1889195728046d494ac5e6d9262ccd37f220b7e06346da68e0be1c2dd446b5f1"
        );
        let malformed = ["/bin/echo\nUser=root".into()];
        unit.command = &malformed;
        assert!(render(&unit, &placement).is_err());
        Ok(())
    }
}
