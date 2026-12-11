//! Renders a Process's systemd unit and its environment file.
//!
//! Ported from the old Orbit Rust Gateway, `apps/gateway-rust/src/process_admission/node.rs`
//! (`render`, `valid_user`, `valid_mount`, `environment_key`, `directive_path`,
//! `quote_argument`). In Orbit the agent renders, because it carries out the whole
//! `process.create` action. A unit in an Instance container gets the lines of Orbit's
//! `SystemdProcessRenderer` for a container target: the app account's group and umask, its
//! home, the container's `PATH`, and the application's `.env` as optional environment values.
//!
//! systemd reads `EnvironmentFile=` as root and follows links. The app account owns the workspace and could point its
//! `.env` at another Process's root-only environment file, so a container unit never names the `.env` there: the
//! unit starts [`DOTENV_LOADER`] as its own account, which reads the `.env` and then runs the command.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};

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
    /// A file systemd reads values from when it exists, such as the application's `.env`.
    pub environment_file: Option<String>,
    /// A development container's `instance.env`, read last when it exists, so the Instance's domain
    /// (`APP_URL`, `ORBIT_DEV_SERVER_ORIGIN`) wins over the Process's own values.
    pub instance_env: Option<String>,
    pub placement: Placement,
}

/// Where the unit runs.
#[derive(Debug, Clone, PartialEq)]
pub enum Placement {
    Node,
    /// An Instance container: the unit runs in the app account's group with umask 0007, its
    /// `HOME` and the container's `PATH`, as FrankenPHP does.
    Container {
        home: String,
        path: String,
    },
}

#[derive(Debug, PartialEq)]
pub struct Files {
    pub unit: String,
    pub content: String,
    /// `(path, content)` of the environment file, when the Process has environment values.
    /// The file is named by its content's digest ([`environment_path`]), so a changed
    /// environment is a new file and the unit that names it is a new unit.
    pub environment: Option<(String, String)>,
}

/// Loads the application's `.env` (`$1`) as the unit's account, then runs the command (`$2...`). It reads what
/// systemd's `EnvironmentFile=` reads: `NAME=value` lines, `#` and `;` comments, one pair of surrounding quotes, and the
/// last value of a name. A name the unit already sets keeps its value, so the `.env` stays below the Process's own
/// values and `instance.env`. A missing or unreadable file sets nothing.
pub const DOTENV_LOADER: &str = concat!(
    "__orbit_file=$1; shift; __orbit_ours=' '; ",
    "if [ -r \"$__orbit_file\" ]; then __orbit_cr=$(printf '\\r'); ",
    "while IFS= read -r __orbit_line || [ -n \"$__orbit_line\" ]; do ",
    "__orbit_line=${__orbit_line%\"$__orbit_cr\"}; ",
    "__orbit_line=${__orbit_line#\"${__orbit_line%%[![:space:]]*}\"}; ",
    "case $__orbit_line in ''|[!A-Za-z_]*) continue;; *=*) ;; *) continue;; esac; ",
    "__orbit_key=${__orbit_line%%=*}; ",
    "__orbit_key=${__orbit_key%\"${__orbit_key##*[![:space:]]}\"}; ",
    "case $__orbit_key in ''|*[!A-Za-z0-9_]*) continue;; esac; ",
    "case $__orbit_ours in *\" $__orbit_key \"*) ;; ",
    "*) eval \"[ -z \\\"\\${$__orbit_key+set}\\\" ]\" || continue; ",
    "__orbit_ours=\"$__orbit_ours$__orbit_key \";; esac; ",
    "__orbit_value=${__orbit_line#*=}; ",
    "__orbit_value=${__orbit_value#\"${__orbit_value%%[![:space:]]*}\"}; ",
    "case $__orbit_value in ",
    "\\\"*\\\"|\\'*\\') __orbit_value=${__orbit_value#?}; __orbit_value=${__orbit_value%?};; ",
    "*) __orbit_value=${__orbit_value%\"${__orbit_value##*[![:space:]]}\"};; esac; ",
    "export \"$__orbit_key=$__orbit_value\"; ",
    "done < \"$__orbit_file\"; fi; exec \"$@\""
);

/// The restart policy when the Process names none.
pub const DEFAULT_RESTART_POLICY: &str = "always";

/// The folder of Process `id`'s environment files: `<environment_dir>/<id>`.
pub fn environment_folder(environment_dir: &str, id: u64) -> String {
    format!("{environment_dir}/{id}")
}

/// The environment file with `content`: `<environment_dir>/<id>/<sha256 of content>.env`.
pub fn environment_path(environment_dir: &str, id: u64, content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut name = String::with_capacity(64);
    for byte in digest {
        let _ = write!(name, "{byte:02x}");
    }
    format!("{}/{name}.env", environment_folder(environment_dir, id))
}

/// The first line of every environment file of Process `id`.
pub fn environment_marker(id: u64) -> String {
    format!("# Orbit Process {id}\n")
}

/// Renders the unit `<prefix>-process-<id>-<name>.service`. `environment_dir` holds the
/// root-only environment files, one folder per Process ([`environment_path`]).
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
    // Only a file in the Instance's workspace, never one on the node. The unit reads it as its own
    // account ([`DOTENV_LOADER`]), so a link there never reaches a root-only file.
    match (&spec.environment_file, &spec.placement) {
        (None, _) => {}
        (Some(_), Placement::Node) => return bad("a node Process has no environment file"),
        (Some(file), Placement::Container { .. }) if !orbit_proto::is_workspace_file(file) => {
            return bad("the environment file is a path inside /srv/workspace");
        }
        (Some(_), Placement::Container { .. }) => {}
    }
    match (&spec.instance_env, &spec.placement) {
        (None, _) => {}
        (Some(_), Placement::Node) => return bad("a node Process has no instance.env"),
        (Some(file), Placement::Container { .. }) if !valid_mount(file) => {
            return bad("the instance.env is an absolute path");
        }
        (Some(_), Placement::Container { .. }) => {}
    }
    if let Placement::Container { home, path } = &spec.placement
        && (!valid_mount(home) || path.contains(['\0', '\r', '\n', '"', '%', '$']))
    {
        return bad("the container's home and PATH fit a unit line");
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
        let mut content = environment_marker(spec.id);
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
        Some((
            environment_path(environment_dir, spec.id, &content),
            content,
        ))
    };

    let mut content = format!(
        "[Unit]\nDescription=Orbit process {}\nX-Orbit-Process-ID={}\n",
        spec.name, spec.id
    );
    content.push_str(match spec.placement {
        Placement::Node => "After=network-online.target\nWants=network-online.target\n",
        Placement::Container { .. } => "After=network.target\n",
    });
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
    let _ = write!(content, "\n[Service]\nType=simple\nUser={}\n", spec.user);
    if let Placement::Container { .. } = spec.placement {
        let _ = write!(content, "Group={}\nUMask=0007\n", spec.user);
    }
    let _ = writeln!(content, "WorkingDirectory={directory}");
    if let Placement::Container { home, path } = &spec.placement {
        let _ = write!(
            content,
            "Environment=HOME={}\nEnvironment=PATH={path}\nEnvironment=NODE_USE_SYSTEM_CA=1\n",
            directive_path(home)
        );
    }
    if let Some((path, _)) = &environment {
        let _ = writeln!(content, "EnvironmentFile={}", directive_path(path));
    }
    if let Some(file) = &spec.instance_env {
        let _ = writeln!(content, "EnvironmentFile=-{}", directive_path(file));
    }
    let loader = spec
        .environment_file
        .as_deref()
        .map(|file| ["/bin/sh", "-c", DOTENV_LOADER, "orbit-dotenv", file].map(quote_argument));
    let command = loader
        .into_iter()
        .flatten()
        .chain(spec.command.iter().map(|arg| quote_argument(arg)))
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
    orbit_proto::is_canonical_path(path)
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
            environment_file: None,
            instance_env: None,
            placement: Placement::Node,
        }
    }

    /// Ported from `renders_node_unit_and_managed_environment`.
    #[test]
    fn renders_the_unit_and_environment_file() {
        let files = render(&spec(), "orbit", "/etc/orbit/processes").unwrap();
        assert_eq!(files.unit, "orbit-process-8-test-worker.service");
        let (path, env) = files.environment.expect("environment file");
        assert_eq!(env, "# Orbit Process 8\nDATA=\"a\\\"b\\\\c\"\n");
        // The file is named by its content's digest.
        let digest = path
            .strip_prefix("/etc/orbit/processes/8/")
            .and_then(|p| p.strip_suffix(".env"))
            .expect("the Process's folder");
        assert_eq!(digest.len(), 64);
        assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(path, environment_path("/etc/orbit/processes", 8, &env));
        assert_eq!(
            files.content.replace(digest, "DIGEST"),
            "[Unit]\nDescription=Orbit process test-worker\nX-Orbit-Process-ID=8\n\
             After=network-online.target\nWants=network-online.target\n\
             RequiresMountsFor=/srv/work\\x20directory\n\n\
             [Service]\nType=simple\nUser=orbit\nWorkingDirectory=/srv/work\\x20directory\n\
             EnvironmentFile=/etc/orbit/processes/8/DIGEST.env\n\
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

    /// Orbit's container lines (`SystemdProcessRenderer` with a container target).
    #[test]
    fn renders_a_container_unit_with_the_app_account_and_the_dotenv() {
        let mut s = spec();
        s.user = "www-data".into();
        s.working_directory = Some("/srv/workspace".into());
        s.required_mount_paths.clear();
        s.restart_policy = "always".into();
        s.command = vec![
            "/opt/php/bin/php".into(),
            "artisan".into(),
            "queue:work".into(),
        ];
        s.environment_file = Some("/srv/workspace/.env".into());
        s.placement = Placement::Container {
            home: "/var/www".into(),
            path: "/opt/php/bin:/usr/bin:/bin".into(),
        };
        let files = render(&s, "orbit", "/etc/orbit/processes").unwrap();
        let (path, env) = files.environment.clone().unwrap();
        assert_eq!(
            files
                .content
                .replace(&path, "/etc/orbit/processes/8/DIGEST.env"),
            "[Unit]\nDescription=Orbit process test-worker\nX-Orbit-Process-ID=8\n\
             After=network.target\n\n\
             [Service]\nType=simple\nUser=www-data\nGroup=www-data\nUMask=0007\n\
             WorkingDirectory=/srv/workspace\n\
             Environment=HOME=/var/www\nEnvironment=PATH=/opt/php/bin:/usr/bin:/bin\n\
             Environment=NODE_USE_SYSTEM_CA=1\n\
             EnvironmentFile=/etc/orbit/processes/8/DIGEST.env\n\
             ExecStart=\"/bin/sh\" \"-c\" \"LOADER\" \"orbit-dotenv\" \"/srv/workspace/.env\" \
             \"/opt/php/bin/php\" \"artisan\" \"queue:work\"\nRestart=always\nRestartSec=2\n\n\
             [Install]\nWantedBy=multi-user.target\n"
                .replace("\"LOADER\"", &quote_argument(DOTENV_LOADER))
        );
        // systemd never reads the app account's `.env` as root.
        assert!(!files.content.contains("EnvironmentFile=-/srv/workspace"));
        // The values stay in the root-only file, as on the node.
        assert!(path.starts_with("/etc/orbit/processes/8/"));
        assert!(env.contains("DATA="));
        assert!(!files.content.contains("a\"b"));
    }

    /// A development container's unit reads `instance.env` last, so the Instance's domain wins over the Process's
    /// own values; a dev-server preset reads no application `.env`.
    #[test]
    fn a_development_unit_reads_instance_env_last() {
        let mut s = spec();
        s.user = "www-data".into();
        s.working_directory = Some("/srv/workspace".into());
        s.required_mount_paths.clear();
        s.command = vec!["/opt/rt/current/bin/vp".into(), "dev".into()];
        s.environment_file = None;
        s.instance_env = Some("/etc/orbit/instance.env".into());
        s.placement = Placement::Container {
            home: "/var/www".into(),
            path: "/opt/rt/current/bin:/usr/bin:/bin".into(),
        };
        let files = render(&s, "orbit", "/etc/orbit/processes").unwrap();
        let (own, _) = files.environment.as_ref().unwrap();
        let own_at = files
            .content
            .find(&format!("EnvironmentFile={own}"))
            .unwrap();
        let instance_at = files
            .content
            .find("EnvironmentFile=-/etc/orbit/instance.env\n")
            .unwrap();
        assert!(own_at < instance_at, "{}", files.content);
        assert!(!files.content.contains("/srv/workspace/.env"));
        assert!(!files.content.contains("UnsetEnvironment"));
        // A node Process has no instance.env.
        s.placement = Placement::Node;
        s.user = "orbit".into();
        assert!(render(&s, "orbit", "/e").is_err());
    }

    /// The loader reads the `.env` as the unit's account the way `EnvironmentFile=` does, below the unit's own values.
    #[test]
    fn the_dotenv_loader_sets_only_what_the_unit_leaves_unset() {
        let dir = tempfile::tempdir().unwrap();
        let dotenv = dir.path().join(".env");
        std::fs::write(
            &dotenv,
            "# comment\n; comment\nAPP_NAME=\"My App\"\r\n  SPACED = padded value  \n\
             SINGLE='$NOT_EXPANDED'\nOWN=from-dotenv\nLAST=first\nLAST=second\n\
             1BAD=x\nexport BAD=x\nBAD-NAME=x\nEMPTY=\nTAIL=no-newline",
        )
        .unwrap();
        let run = |file: &std::path::Path| {
            let out = std::process::Command::new("/bin/sh")
                .args(["-c", DOTENV_LOADER, "orbit-dotenv"])
                .arg(file)
                .arg("/usr/bin/env")
                .env_clear()
                .env("OWN", "from-unit")
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            let env = String::from_utf8(out.stdout).unwrap();
            env.lines()
                .filter_map(|line| line.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .filter(|(k, _)| !matches!(k.as_str(), "PWD" | "SHLVL" | "_" | "OLDPWD"))
                .collect::<BTreeMap<_, _>>()
        };
        assert_eq!(
            run(&dotenv),
            BTreeMap::from([
                ("APP_NAME".into(), "My App".into()),
                ("SPACED".into(), "padded value".into()),
                ("SINGLE".into(), "$NOT_EXPANDED".into()),
                ("OWN".into(), "from-unit".into()),
                ("LAST".into(), "second".into()),
                ("EMPTY".into(), String::new()),
                ("TAIL".into(), "no-newline".into()),
            ])
        );
        // No `.env` sets nothing and still runs the command.
        assert_eq!(
            run(&dir.path().join("missing")),
            BTreeMap::from([("OWN".into(), "from-unit".into())])
        );
    }

    /// A changed environment is a new file, and so a new unit; the same values are the same file.
    #[test]
    fn a_changed_environment_names_a_new_file() {
        let first = render(&spec(), "orbit", "/e").unwrap();
        let again = render(&spec(), "orbit", "/e").unwrap();
        assert_eq!(first, again);
        let mut s = spec();
        s.environment.insert("DATA".into(), "other".into());
        let changed = render(&s, "orbit", "/e").unwrap();
        assert_ne!(first.environment.unwrap().0, changed.environment.unwrap().0);
        assert_ne!(first.content, changed.content);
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
            Box::new(|s| s.environment_file = Some("../.env".into())),
            Box::new(|s| s.environment_file = Some("/srv/workspace/.env".into())),
            Box::new(|s| s.environment_file = Some("/etc/orbit/gateway.env".into())),
            Box::new(|s| s.instance_env = Some("/etc/orbit/instance.env".into())),
            Box::new(|s| {
                s.placement = Placement::Container {
                    home: "/var/www".into(),
                    path: "/bin\nUser=root".into(),
                }
            }),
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

    /// A container unit reads its environment file only from the Instance's workspace: a bad
    /// stored path (a node's secrets, another Process's file, a dot segment) is never rendered.
    #[test]
    fn a_container_environment_file_stays_in_the_workspace() {
        let container = |file: &str| {
            let mut s = spec();
            s.user = "www-data".into();
            s.environment_file = Some(file.into());
            s.placement = Placement::Container {
                home: "/var/www".into(),
                path: "/usr/bin:/bin".into(),
            };
            render(&s, "orbit", "/etc/orbit/processes")
        };
        assert!(container("/srv/workspace/apps/web/.env").is_ok());
        for bad in [
            "/etc/orbit/gateway.env",
            "/etc/orbit/agent.env",
            "/etc/orbit/processes/9/abc.env",
            "/srv/workspace",
            "/srv/workspace/../etc/shadow",
            "/srv/workspace2/.env",
        ] {
            assert!(
                matches!(container(bad), Err(ProcessError::Invalid { .. })),
                "{bad}"
            );
        }
    }
}
