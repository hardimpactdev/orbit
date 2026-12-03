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

pub fn render(unit: &Unit<'_>, placement: &Placement) -> laravel::Result<Files> {
    render_host(unit, placement, None)
}

/// Render an ordinary Instance checkout service with its admitted environment and certificate paths.
pub fn render_registration(
    unit: &Unit<'_>,
    placement: &Placement,
    environment_file: &str,
    certificate_dir: &str,
) -> laravel::Result<Files> {
    if !valid_mount(environment_file) || !valid_mount(certificate_dir) {
        return Err(laravel::abort_with(
            422,
            "process.installation_input_invalid",
        ));
    }
    render_host(unit, placement, Some((environment_file, certificate_dir)))
}

fn render_host(
    unit: &Unit<'_>,
    placement: &Placement,
    instance: Option<(&str, &str)>,
) -> laravel::Result<Files> {
    let invalid = || laravel::abort_with(422, "process.installation_input_invalid");
    let service = super::service_name(unit.id, unit.name).ok_or_else(invalid)?;
    let user = unit.user.unwrap_or(&placement.user);
    if !valid_user(user)
        || unit.user == Some("root")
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
        ) {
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
        "[Unit]\nDescription=Orbit process {}\nX-Orbit-Process-ID={}\nAfter=network-online.target\nWants=network-online.target\n",
        unit.name, unit.id
    );
    if !unit.required_mount_paths.is_empty() {
        let mounts = unit
            .required_mount_paths
            .iter()
            .map(|path| directive_path(path))
            .collect::<Vec<_>>()
            .join(" ");
        content.push_str(&format!("RequiresMountsFor={mounts}\n"));
    }
    let directory = directive_path(unit.working_directory.unwrap_or(&placement.directory));
    content.push_str(&format!(
        "\n[Service]\nType=simple\nUser={user}\nWorkingDirectory={directory}\n"
    ));
    content.push_str("Environment=PATH=/usr/local/bin:/opt/orbit/composer/vendor/bin:/usr/bin:/bin\nEnvironment=NODE_USE_SYSTEM_CA=1\n");
    if let Some((path, _)) = instance {
        content.push_str(&format!("EnvironmentFile=-{}\n", directive_path(path)));
    }
    if let Some((path, _)) = &environment {
        content.push_str(&format!("EnvironmentFile={path}\n"));
    }
    let mut prefix = Vec::new();
    if let Some((_, certificate_dir)) = instance {
        prefix.push("/usr/bin/env".to_owned());
        for (key, file) in [
            ("VITE_DEV_SERVER_CERT", "cert.pem"),
            ("VITE_DEV_SERVER_KEY", "key.pem"),
        ] {
            let path = format!("{certificate_dir}/{file}");
            content.push_str(&format!("Environment={key}={}\n", directive_path(&path)));
            prefix.push(format!("{key}={path}"));
        }
    }
    let command = prefix
        .iter()
        .chain(unit.command)
        .map(|arg| quote_argument(arg))
        .collect::<Vec<_>>()
        .join(" ");
    content.push_str(&format!(
        "ExecStart={command}\nRestart={restart}\nRestartSec=2\n"
    ));
    if instance.is_none()
        && let [_, artisan, horizon, ..] = unit.command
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
