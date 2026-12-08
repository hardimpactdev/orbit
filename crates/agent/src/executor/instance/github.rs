//! Converges a development workspace's origin and the guest entry points for on-demand credentials.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use orbit_incus::{DeviceRequest, FileOwner, FilePath, Inner, Local, Session};

use super::{AGENT_UID, WORKSPACE, incus::incus_error};

const GIT_HELPER: &str = "credential.https://github.com.helper";
const GH_WRAPPER: &str = "/usr/local/bin/gh";
const WAIT: Duration = Duration::from_secs(60);

/// The mount contains only the listener. It lives in a stable location across agent restarts and Instance transfers.
pub(crate) fn host_directory(prefix: &str) -> String {
    format!("/var/lib/{prefix}-github")
}

const GUEST_DIRECTORY: &str = "/opt/orbit-github-credentials";
pub(crate) const SOCKET_NAME: &str = "credentials.sock";
const DEVICE_NAME: &str = "orbit-github";

fn socket_request(socket: &str, operation: &str) -> String {
    format!(
        "/usr/bin/curl -q -fsS --noproxy '*' --max-time 15 --unix-socket '{socket}' \\
         --data-binary @- 'http://localhost/{operation}'"
    )
}

fn helper() -> String {
    let request = socket_request(&format!("{GUEST_DIRECTORY}/{SOCKET_NAME}"), "git");
    format!(
        r#"#!/bin/sh
set +x
[ "$1" = get ] || exit 0
protocol=
host=
path=
while IFS= read -r line && [ -n "$line" ]; do
    case "$line" in
        protocol=*) protocol=${{line#*=}} ;;
        host=*) host=${{line#*=}} ;;
        path=*) path=${{line#*=}} ;;
    esac
done
[ "$protocol" = https ] && [ "$host" = github.com ] && [ -n "$path" ] || exit 0
token=$(printf '%s' "$path" | {request} 2>/dev/null) || exit 0
printf 'username=x-access-token\npassword=%s\n\n' "$token"
"#
    )
}

fn gh_wrapper() -> String {
    let request = socket_request(&format!("{GUEST_DIRECTORY}/{SOCKET_NAME}"), "gh");
    format!(
        r#"#!/bin/sh
set +x
GH_TOKEN=$({request} </dev/null) || exit 1
export GH_TOKEN
exec /usr/bin/gh "$@"
"#
    )
}

/// Converges the read-only mount of the agent's socket directory into this development Instance.
fn mount(prefix: &str, project: &str, name: &str, socket: Option<String>) -> Result<(), String> {
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: DEVICE_NAME.into(),
        socket,
        timeout_ms: 60_000,
        config: Some(BTreeMap::from([
            ("type".into(), "disk".into()),
            ("source".into(), host_directory(prefix)),
            ("path".into(), GUEST_DIRECTORY.into()),
            // Incus validates the old source at import, before the stopped Instance can rebind it.
            ("required".into(), "false".into()),
            ("readonly".into(), "true".into()),
            ("shift".into(), "false".into()),
        ])),
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(incus_error)
}

/// Remaps an imported Instance's configured socket device before boot on this node.
pub(super) fn rebind(prefix: &str, project: &str, name: &str) -> Result<(), String> {
    let container =
        super::incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    if container.expanded_devices.contains_key(DEVICE_NAME) {
        mount(prefix, project, name, None)?;
    }
    Ok(())
}

/// Clears the old credential files, including those a copy or adopted seed may still contain before boot.
pub(super) fn remove_pushed_credentials(
    client: &Local,
    prefix: &str,
    project: &str,
    name: &str,
) -> Result<(), String> {
    for old in [
        format!("/var/lib/{prefix}/github/token"),
        format!("/etc/profile.d/90-{prefix}-github.sh"),
    ] {
        let path = FilePath::new(project, name, &old).map_err(incus_error)?;
        client
            .delete_file(path, Instant::now() + WAIT)
            .map_err(incus_error)?;
    }
    Ok(())
}

fn write_helpers(
    client: &Local,
    prefix: &str,
    project: &str,
    name: &str,
) -> Result<String, String> {
    let deadline = Instant::now() + WAIT;
    for directory in ["/usr/local/libexec", "/usr/local/bin"] {
        let path = FilePath::new(project, name, directory).map_err(incus_error)?;
        if client
            .stat_file(path, deadline)
            .map_err(incus_error)?
            .is_none()
        {
            client
                .make_dir(
                    path,
                    FileOwner {
                        uid: 0,
                        gid: 0,
                        mode: 0o755,
                    },
                    deadline,
                )
                .map_err(incus_error)?;
        }
    }
    let helper_path = format!("/usr/local/libexec/{prefix}-git-credential");
    for (path, body) in [(&*helper_path, helper()), (GH_WRAPPER, gh_wrapper())] {
        let path = FilePath::new(project, name, path).map_err(incus_error)?;
        client
            .put_file(
                path,
                FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                },
                body.len() as u64,
                body.as_bytes(),
                deadline,
            )
            .map_err(incus_error)?;
    }
    Ok(helper_path)
}

fn configure_origin(
    url: &str,
    mut git: impl FnMut(&[&str]) -> Result<(), String>,
) -> Result<(), String> {
    git(&["--replace-all", "remote.origin.url", url])?;
    git(&["--replace-all", "remote.origin.pushurl", url])?;
    git(&[
        "--replace-all",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/origin/*",
    ])
}

/// Installs the guest entry points and updates origin for create, resumed create and deploy.
pub(super) fn converge(prefix: &str, project: &str, name: &str, url: &str) -> Result<(), String> {
    let files = Local::default();
    remove_pushed_credentials(&files, prefix, project, name)?;
    let incus = Inner::node(None).map_err(incus_error)?;
    let workspace = Session {
        cwd: Some(WORKSPACE),
        uid: Some(AGENT_UID),
        gid: Some(AGENT_UID),
        ..Session::default()
    };
    let run = |session: &Session<'_>, argv: &[&str], timeout: Duration| {
        let argv = argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
        incus
            .exec_as(project, name, &argv, session, Instant::now() + timeout)
            .map_err(incus_error)
    };
    let root = Session::default();
    let packages = run(
        &root,
        &[
            "/usr/bin/dpkg-query",
            "-W",
            "-f=${db:Status-Status}\\n",
            "curl",
            "gh",
        ],
        WAIT,
    )?;
    if packages.code != 0 || packages.stdout != b"installed\ninstalled\n" {
        let apt = Session {
            environment: &[
                ("DEBIAN_FRONTEND", "noninteractive"),
                ("NEEDRESTART_MODE", "l"),
            ],
            ..root
        };
        let timeout = Duration::from_secs(300);
        let update = run(&apt, &["/usr/bin/apt-get", "-q", "update"], timeout)?;
        if update.code != 0 {
            return Err("github.credentials: cannot read the container's package index".into());
        }
        let install = run(
            &apt,
            &[
                "/usr/bin/apt-get",
                "-qy",
                "install",
                "--no-install-recommends",
                "--no-remove",
                "curl",
                "gh",
            ],
            timeout,
        )?;
        if install.code != 0 {
            return Err("github.credentials: cannot install curl and gh in the container".into());
        }
    }
    mount(prefix, project, name, None)?;
    let helper_path = write_helpers(&files, prefix, project, name)?;
    for args in [
        ["--replace-all", GIT_HELPER, ""],
        ["--add", GIT_HELPER, helper_path.as_str()],
        [
            "--replace-all",
            "credential.https://github.com.useHttpPath",
            "true",
        ],
    ] {
        let [option, key, value] = args;
        let command = ["/usr/bin/git", "config", "--system", option, key, value];
        if run(&root, &command, WAIT)?.code != 0 {
            return Err(format!("github.credentials: cannot configure {key}"));
        }
    }
    configure_origin(url, |args| {
        let mut command = ["/usr/bin/git", "config", "--local"].to_vec();
        command.extend_from_slice(args);
        if run(&workspace, &command, WAIT)?.code != 0 {
            return Err(format!("github.credentials: cannot configure {}", args[1]));
        }
        Ok(())
    })
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
