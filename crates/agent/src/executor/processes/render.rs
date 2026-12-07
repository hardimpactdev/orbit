//! Renders a Process's systemd unit and its environment file.
//!
//! Ported from the old Orbit Rust Gateway, `apps/gateway-rust/src/process_admission/node.rs`
//! (`render`, `valid_user`, `valid_mount`, `environment_key`, `directive_path`,
//! `quote_argument`). In Orbit the agent renders, because it carries out the whole
//! `process.create` action.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::unit::{ProcessError, invalid, unit_name};

/// What a unit is rendered from. `environment` holds secrets: never log it.
#[derive(Debug, Clone, PartialEq)]
pub struct Spec {
    pub id: u64,
    pub name: String,
    /// The account the unit runs as; never root.
    pub user: String,
    /// `None` runs in the user's home (`WorkingDirectory=~`).
    pub working_directory: Option<String>,
    pub command: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub required_mount_paths: Vec<String>,
    pub restart_policy: String,
}

#[derive(Debug, PartialEq)]
pub struct Files {
    pub unit: String,
    pub content: String,
    /// `(path, content)` of the environment file, when the Process has environment values.
    pub environment: Option<(String, String)>,
}

/// The restart policy when the Process names none.
pub const DEFAULT_RESTART_POLICY: &str = "always";

/// Renders the unit `<prefix>-process-<id>-<name>.service`. `environment_dir` holds one
/// root-only file per Process, `<environment_dir>/<id>.env`.
pub fn render(spec: &Spec, prefix: &str, environment_dir: &str) -> Result<Files, ProcessError> {
    let unit = unit_name(prefix, spec.id, &spec.name)?;
    let bad = |check: &str| Err(invalid(check));
    if !valid_user(&spec.user) || spec.user == "root" {
        return bad("the user is an existing non-root account name");
    }
    match spec.command.first() {
        Some(first) if first.starts_with('/') || (!first.is_empty() && !first.contains('/')) => {}
        _ => return bad("the command starts with an absolute path or a program name"),
    }
    if spec.command.len() > 64
        || spec
            .command
            .iter()
            .any(|arg| arg.contains(['\0', '\r', '\n']))
    {
        return bad("the command is 1 to 64 arguments without line breaks");
    }
    if spec.required_mount_paths.len() > 64
        || !spec.required_mount_paths.iter().all(|p| valid_mount(p))
        || has_duplicates(&spec.required_mount_paths)
    {
        return bad("the required mount paths are unique absolute paths");
    }
    if spec
        .working_directory
        .as_deref()
        .is_some_and(|d| !valid_mount(d))
    {
        return bad("the working directory is an absolute path");
    }
    let restart = match spec.restart_policy.as_str() {
        "never" => "no",
        "on-failure" => "on-failure",
        "always" | "unless-stopped" => "always",
        _ => return bad("the restart policy is never, on-failure, always or unless-stopped"),
    };

    let environment = if spec.environment.is_empty() {
        None
    } else {
        let mut content = format!("# Orbit Process {}\n", spec.id);
        for (name, value) in &spec.environment {
            if !environment_key(name) || value.contains(['\0', '\r', '\n']) {
                return bad("environment names are identifiers and values have no line breaks");
            }
            let _ = writeln!(
                content,
                "{name}=\"{}\"",
                value.replace('\\', "\\\\").replace('"', "\\\"")
            );
        }
        Some((format!("{environment_dir}/{}.env", spec.id), content))
    };

    let mut content = format!(
        "[Unit]\nDescription=Orbit process {}\nX-Orbit-Process-ID={}\nAfter=network-online.target\nWants=network-online.target\n",
        spec.name, spec.id
    );
    if !spec.required_mount_paths.is_empty() {
        let mounts = spec
            .required_mount_paths
            .iter()
            .map(|path| directive_path(path))
            .collect::<Vec<_>>()
            .join(" ");
        let _ = writeln!(content, "RequiresMountsFor={mounts}");
    }
    let directory = spec
        .working_directory
        .as_deref()
        .map_or_else(|| "~".to_owned(), directive_path);
    let _ = write!(
        content,
        "\n[Service]\nType=simple\nUser={}\nWorkingDirectory={directory}\n",
        spec.user
    );
    if let Some((path, _)) = &environment {
        let _ = writeln!(content, "EnvironmentFile={}", directive_path(path));
    }
    let command = spec
        .command
        .iter()
        .map(|arg| quote_argument(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let _ = write!(
        content,
        "ExecStart={command}\nRestart={restart}\nRestartSec=2\n"
    );
    content.push_str("\n[Install]\nWantedBy=multi-user.target\n");
    Ok(Files {
        unit,
        content,
        environment,
    })
}

fn has_duplicates(items: &[String]) -> bool {
    let mut seen = std::collections::BTreeSet::new();
    !items.iter().all(|i| seen.insert(i))
}

pub fn valid_user(name: &str) -> bool {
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

    type Change = Box<dyn Fn(&mut Spec)>;

    fn spec() -> Spec {
        Spec {
            id: 8,
            name: "test-worker".into(),
            user: "orbit".into(),
            working_directory: Some("/srv/work directory".into()),
            command: vec!["/bin/echo".into(), "$literal%".into()],
            environment: BTreeMap::from([("DATA".into(), r#"a"b\c"#.into())]),
            required_mount_paths: vec!["/srv/work directory".into()],
            restart_policy: "unless-stopped".into(),
        }
    }

    /// Ported from `renders_node_unit_and_managed_environment`.
    #[test]
    fn renders_the_unit_and_environment_file() {
        let files = render(&spec(), "orbit", "/etc/orbit/processes").unwrap();
        assert_eq!(files.unit, "orbit-process-8-test-worker.service");
        let (path, env) = files.environment.expect("environment file");
        assert_eq!(path, "/etc/orbit/processes/8.env");
        assert_eq!(env, "# Orbit Process 8\nDATA=\"a\\\"b\\\\c\"\n");
        assert_eq!(
            files.content,
            "[Unit]\nDescription=Orbit process test-worker\nX-Orbit-Process-ID=8\n\
             After=network-online.target\nWants=network-online.target\n\
             RequiresMountsFor=/srv/work\\x20directory\n\n\
             [Service]\nType=simple\nUser=orbit\nWorkingDirectory=/srv/work\\x20directory\n\
             EnvironmentFile=/etc/orbit/processes/8.env\n\
             ExecStart=\"/bin/echo\" \"$$literal%%\"\nRestart=always\nRestartSec=2\n\n\
             [Install]\nWantedBy=multi-user.target\n"
        );
        // The secret value stays out of the world-readable unit.
        assert!(!files.content.contains("a\"b"));
    }

    #[test]
    fn defaults_to_the_home_folder_and_no_environment_file() {
        let mut s = spec();
        s.working_directory = None;
        s.environment.clear();
        s.required_mount_paths.clear();
        s.restart_policy = "never".into();
        s.command = vec!["php".into(), "artisan".into(), "queue:work".into()];
        let files = render(&s, "orbit-omega", "/etc/orbit-omega/processes").unwrap();
        assert_eq!(files.unit, "orbit-omega-process-8-test-worker.service");
        assert!(files.environment.is_none());
        assert!(files.content.contains("WorkingDirectory=~\n"));
        assert!(files.content.contains("Restart=no\n"));
        assert!(!files.content.contains("EnvironmentFile"));
    }

    #[test]
    fn refuses_input_that_could_change_the_unit() {
        let cases: Vec<Change> = vec![
            Box::new(|s| s.command = vec!["/bin/echo\nUser=root".into()]),
            Box::new(|s| s.command = vec!["bin/echo".into()]),
            Box::new(|s| s.command = vec![]),
            Box::new(|s| s.user = "root".into()),
            Box::new(|s| s.user = "../orbit".into()),
            Box::new(|s| s.restart_policy = "sometimes".into()),
            Box::new(|s| {
                s.environment
                    .insert("A".into(), "x\nExecStart=/bin/sh".into());
            }),
            Box::new(|s| {
                s.environment.insert("1A".into(), "x".into());
            }),
            Box::new(|s| s.required_mount_paths = vec!["/a/../b".into()]),
            Box::new(|s| s.required_mount_paths = vec!["/a".into(), "/a".into()]),
            Box::new(|s| s.working_directory = Some("relative".into())),
            Box::new(|s| s.name = "Bad".into()),
        ];
        for (i, change) in cases.iter().enumerate() {
            let mut s = spec();
            change(&mut s);
            assert!(
                matches!(render(&s, "orbit", "/e"), Err(ProcessError::Invalid { .. })),
                "case {i}"
            );
        }
    }
}
