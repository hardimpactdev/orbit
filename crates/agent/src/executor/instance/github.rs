//! Converges a development workspace's origin and the guest entry points for on-demand credentials.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use orbit_git::HardenedGit;
use orbit_incus::{DeviceRequest, FileOwner, FilePath, Inner, Local, Session, State};

use super::{AGENT_UID, WORKSPACE, incus::incus_error};

const GIT_HELPER: &str = "credential.https://github.com.helper";
const GIT_HELPER_PATHS: &str = "credential.https://github.com.useHttpPath";
const GH_WRAPPER: &str = "/usr/local/bin/gh";
/// What `gh` says in a restricted clone, which has no GitHub credential.
const GH_DISABLED: &str = "gh is disabled inside Orbit task instances; commit locally on the task branch and Orbit publishes for you.";
const WAIT: Duration = Duration::from_secs(60);

/// The mount contains only the listener. It lives in a stable location across agent restarts and Instance transfers.
pub(crate) fn host_directory(prefix: &str) -> String {
    format!("/var/lib/{prefix}-github")
}

const GUEST_DIRECTORY: &str = "/opt/orbit-github-credentials";
pub(crate) const SOCKET_NAME: &str = "credentials.sock";
const DEVICE_NAME: &str = "orbit-github";
pub(super) const RESTRICTED: &str = "user.orbit.restricted_guest";
/// The mark of a restricted clone that keeps it out of the node's compiler cache. Clones from before it carry only
/// [`RESTRICTED`], so [`restricted_config`] reads both.
pub(crate) const RESTRICTED_CLONE: &str = "user.orbit.restricted";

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

/// The `gh` of a restricted clone: it refuses every call with [`GH_DISABLED`] instead of a failed socket request.
fn gh_disabled() -> String {
    format!("#!/bin/sh\necho '{GH_DISABLED}' >&2\nexit 1\n")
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

fn has_device(project: &str, name: &str) -> Result<bool, String> {
    Ok(super::incus::read(project, name)?
        .ok_or_else(|| format!("container {name} not found"))?
        .expanded_devices
        .contains_key(DEVICE_NAME))
}

/// Whether a container's own configuration marks it as a restricted clone.
pub(crate) fn restricted_config<'a>(get: impl Fn(&str) -> Option<&'a str>) -> bool {
    [RESTRICTED, RESTRICTED_CLONE]
        .into_iter()
        .any(|key| get(key) == Some("true"))
}

/// Marks a restricted clone and keeps the seed's GitHub credential socket out of it.
pub(super) fn restrict(project: &str, name: &str) -> Result<(), String> {
    restrict_at(project, name, None)
}

/// Marks a restricted clone. The create does it as soon as the container exists, before anything is written into it.
pub(super) fn mark_restricted(project: &str, name: &str) -> Result<(), String> {
    mark_restricted_at(project, name, None)
}

fn mark_restricted_at(project: &str, name: &str, socket: Option<String>) -> Result<(), String> {
    orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
        project: project.into(),
        instance: name.into(),
        config: [RESTRICTED, RESTRICTED_CLONE]
            .map(|key| (key.to_owned(), "true".to_owned()))
            .into(),
        timeout_ms: 60_000,
        socket,
    })
    .map(drop)
    .map_err(incus_error)
}

fn restrict_at(project: &str, name: &str, socket: Option<String>) -> Result<(), String> {
    mark_restricted_at(project, name, socket.clone())?;
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: DEVICE_NAME.into(),
        state: State::Absent,
        timeout_ms: 60_000,
        socket,
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(incus_error)
}

pub(super) fn restricted(instance: &super::incus::ExpandedInstance) -> bool {
    instance
        .config
        .get(RESTRICTED)
        .is_some_and(|value| value == "true")
}

/// Remaps an imported Instance's configured socket device before boot on this node.
pub(super) fn rebind(prefix: &str, project: &str, name: &str) -> Result<(), String> {
    if has_device(project, name)? {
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
) -> Result<bool, String> {
    let mut removed = false;
    for old in [
        format!("/var/lib/{prefix}/github/token"),
        format!("/etc/profile.d/90-{prefix}-github.sh"),
    ] {
        let path = FilePath::new(project, name, &old).map_err(incus_error)?;
        removed |= client
            .delete_file(path, Instant::now() + WAIT)
            .map_err(incus_error)?;
    }
    Ok(removed)
}

/// Converges an existing development container during node converge or wake, without booting it.
pub(crate) fn converge_existing(
    prefix: &str,
    project: &str,
    name: &str,
    running: bool,
) -> Result<bool, String> {
    let instance =
        super::incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    if restricted(&instance) || instance.expanded_devices.contains_key(DEVICE_NAME) {
        return Ok(false);
    }
    let files = Local::default();
    migrate_clients(&files, prefix, project, name, running, || {
        Guest::new(project, name)?.install_clients(&files, prefix)
    })
}

fn migrate_clients(
    files: &Local,
    prefix: &str,
    project: &str,
    name: &str,
    running: bool,
    install: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let removed = remove_pushed_credentials(files, prefix, project, name)?;
    let checkout = format!("{WORKSPACE}/.git/config");
    let checkout = FilePath::new(project, name, &checkout).map_err(incus_error)?;
    if running
        && files
            .stat_file(checkout, Instant::now() + WAIT)
            .map_err(incus_error)?
            .is_some()
    {
        install()?;
        return Ok(true);
    }
    Ok(removed)
}

/// Publishes the Git credential helper and the `gh` wrapper, each a root-owned `0755` file put in place by
/// [`Local::publish_file`] as [`refuse_gh`] does: whatever the seed left at either path (another owner or mode, a link
/// elsewhere) is never written through, and a link there is refused. Answers the helper's path.
fn write_helpers(
    client: &Local,
    prefix: &str,
    project: &str,
    name: &str,
) -> Result<String, String> {
    let deadline = Instant::now() + WAIT;
    make_directories(
        client,
        project,
        name,
        &["/usr/local/libexec", "/usr/local/bin"],
    )?;
    let helper_path = format!("/usr/local/libexec/{prefix}-git-credential");
    let owner = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o755,
    };
    for (path, body) in [(&*helper_path, helper()), (GH_WRAPPER, gh_wrapper())] {
        let path = FilePath::new(project, name, path).map_err(incus_error)?;
        super::incus::ensure_file(client, path, owner, body.as_bytes(), deadline)?;
    }
    Ok(helper_path)
}

/// Makes each missing folder of `directories`, root-owned `0755`.
fn make_directories(
    client: &Local,
    project: &str,
    name: &str,
    directories: &[&str],
) -> Result<(), String> {
    let deadline = Instant::now() + WAIT;
    for directory in directories {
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
    Ok(())
}

/// Publishes [`gh_disabled`] over the seed's `gh` wrapper in a restricted clone: a fresh root-owned `0755` file renamed
/// into place in one step, so whatever the clone left at that path (another owner or mode, a link elsewhere) is never
/// written through. A link there is refused.
fn refuse_gh(client: &Local, project: &str, name: &str) -> Result<(), String> {
    make_directories(client, project, name, &["/usr/local/bin"])?;
    let path = FilePath::new(project, name, GH_WRAPPER).map_err(incus_error)?;
    let owner = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o755,
    };
    client
        .publish_file(path, owner, gh_disabled().as_bytes(), Instant::now() + WAIT)
        .map_err(incus_error)
}

/// Installs the guest entry points and updates origin for create, resumed create and deploy.
pub(super) fn converge(prefix: &str, project: &str, name: &str, url: &str) -> Result<(), String> {
    let files = Local::default();
    remove_pushed_credentials(&files, prefix, project, name)?;
    let guest = Guest::new(project, name)?;
    let instance =
        super::incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    if restricted(&instance) {
        guest.disable_clients(&files)?;
    } else {
        guest.install_clients(&files, prefix)?;
    }
    guest.configure_identity()?;
    guest.configure_origin(url)
}

struct Guest<'a> {
    project: &'a str,
    name: &'a str,
    incus: Inner,
}

impl<'a> Guest<'a> {
    fn new(project: &'a str, name: &'a str) -> Result<Self, String> {
        Ok(Self {
            project,
            name,
            incus: Inner::node(None).map_err(incus_error)?,
        })
    }

    fn run(
        &self,
        session: &Session<'_>,
        argv: &[&str],
        timeout: Duration,
    ) -> Result<orbit_incus::Executed, String> {
        let argv = argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>();
        self.incus
            .exec_as(
                self.project,
                self.name,
                &argv,
                session,
                Instant::now() + timeout,
            )
            .map_err(incus_error)
    }

    fn configure_origin(&self, url: &str) -> Result<(), String> {
        let workspace = Session {
            cwd: Some(WORKSPACE),
            uid: Some(AGENT_UID),
            gid: Some(AGENT_UID),
            environment: &HardenedGit::ENV,
        };
        for (key, value) in [
            ("remote.origin.url", url),
            ("remote.origin.pushurl", url),
            ("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"),
        ] {
            let command =
                HardenedGit::argv(&[], &["config", "--local", "--replace-all", key, value]);
            let command: Vec<&str> = command.iter().map(String::as_str).collect();
            if self.run(&workspace, &command, WAIT)?.code != 0 {
                return Err(format!("github.credentials: cannot configure {key}"));
            }
        }
        Ok(())
    }

    /// Gives every checkout in the container [`orbit_git::DEFAULT_USER_NAME`] and [`orbit_git::DEFAULT_USER_EMAIL`] in
    /// the system Git configuration, where a value is not already set. A global or repository value still wins.
    fn configure_identity(&self) -> Result<(), String> {
        let root = Session::default();
        for (key, value) in [
            ("user.name", orbit_git::DEFAULT_USER_NAME),
            ("user.email", orbit_git::DEFAULT_USER_EMAIL),
        ] {
            let held = ["/usr/bin/git", "config", "--system", "--get", key];
            match self.run(&root, &held, WAIT)?.code {
                0 => continue,
                // `--get` answers 1 for a key that is not set.
                1 => {}
                _ => return Err(format!("github.credentials: cannot read {key}")),
            }
            let set = ["/usr/bin/git", "config", "--system", key, value];
            if self.run(&root, &set, WAIT)?.code != 0 {
                return Err(format!("github.credentials: cannot configure {key}"));
            }
        }
        Ok(())
    }

    /// A restricted clone keeps its seed's `gh` wrapper and Git helper, whose socket it no longer has: `gh` becomes a
    /// clear refusal ([`refuse_gh`]) and the helper leaves the system Git configuration, so Git reports no failed
    /// credential request.
    fn disable_clients(&self, files: &Local) -> Result<(), String> {
        refuse_gh(files, self.project, self.name)?;
        self.remove_credential_helper()
    }

    /// Removes the GitHub credential helper and its `useHttpPath` from the system Git configuration; nothing else.
    fn remove_credential_helper(&self) -> Result<(), String> {
        let root = Session::default();
        for key in [GIT_HELPER, GIT_HELPER_PATHS] {
            let command = ["/usr/bin/git", "config", "--system", "--unset-all", key];
            // `--unset-all` answers 5 for a key that is not set.
            if !matches!(self.run(&root, &command, WAIT)?.code, 0 | 5) {
                return Err(format!("github.credentials: cannot remove {key}"));
            }
        }
        Ok(())
    }

    fn ensure_client_packages(&self) -> Result<(), String> {
        let root = Session::default();
        let packages = self.run(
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
            let update = self.run(&apt, &["/usr/bin/apt-get", "-q", "update"], timeout)?;
            if update.code != 0 {
                return Err("github.credentials: cannot read the container's package index".into());
            }
            let install = self.run(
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
                return Err(
                    "github.credentials: cannot install curl and gh in the container".into(),
                );
            }
        }
        Ok(())
    }

    fn install_clients(&self, files: &Local, prefix: &str) -> Result<(), String> {
        self.ensure_client_packages()?;
        let root = Session::default();
        let helper_path = write_helpers(files, prefix, self.project, self.name)?;
        for args in [
            ["--replace-all", GIT_HELPER, ""],
            ["--add", GIT_HELPER, helper_path.as_str()],
            ["--replace-all", GIT_HELPER_PATHS, "true"],
        ] {
            let [option, key, value] = args;
            let command = ["/usr/bin/git", "config", "--system", option, key, value];
            if self.run(&root, &command, WAIT)?.code != 0 {
                return Err(format!("github.credentials: cannot configure {key}"));
            }
        }
        // The device also tells normal wake and converge that the guest entry points are ready.
        mount(prefix, self.project, self.name, None)
    }
}

#[cfg(test)]
#[path = "github_tests.rs"]
mod tests;
