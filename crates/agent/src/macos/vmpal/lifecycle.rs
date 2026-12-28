//! Creation, power operations, destruction and startup reconciliation for macOS VMPal clones.
//!
//! `instance.create` runs its phases in this order, and a failure in any of them deletes the clone:
//!
//! 1. `clone`, `network`, `start`: the clone of the stopped template, `shared` NAT with the Conn Server forward and,
//!    when the order reserves one, the Remote Control forward, no clipboard, drag-and-drop or shared folder, and a boot.
//! 2. The AI forwarder admits the clone before one transfer installs both sets of files.
//!    `home` installs the order's `agent_home_files` under the guest account's `~/.orbit`, and with Remote Control the
//!    Hub's public key (`~/.orbit/remote-control/hub.pub`) and the Instance's id (`~/.orbit/remote-control/instance.json`).
//! 3. `model`: `~/.config/orbit/model.env`, `~/.codex/config.toml` and, when the order names the Instance's
//!    Project, the Instance facts `~/.config/orbit/instance` land in the guest; `model.env` then names that file's
//!    absolute path in `ORBIT_INSTANCE_FILE`. `model.env` also opens Conn Server's QUIC listener to the host bridge
//!    (`CONN_QUIC_HOST`, `CONN_QUIC_ALLOW_PEER`).
//! 4. `conn_bundle`: match the clone's user bundle to the host's released Conn Server, copying only on a hash
//!    mismatch. Then restart Conn Server on an empty state folder with the model environment and its own id.
//! 5. `checkout`: join the host bundle preparation started after `network`, then check out the base branch in
//!    `/srv/workspace` as the task branch. Skipped without a repository.
//! 6. `conn`: the guest's Conn Server answers on its port inside the guest, which names its environment id, and then
//!    once through the host forward, which must name the same id: the forward reaches this clone and no other service.
//!    The listener must run the user bundle's executable with the host's SHA-256. Bundle failures use phase `conn`.
//!
//! A wake keeps the clone's disk, so the tools a create installed can be older than the Hub that dispatches the next
//! turn. A task's `instance.wake_task` carries the current receipt files and brings them and the Conn Server bundle up to date
//! through the same installers, on Conn Server's kept state ([`refresh_review_tools`]).
//!
//! Conn Server needs no project row for the workspace: the Conn relay launches task threads on the folder itself.
//!
//! All decisions live here against the [`Host`] trait, so Linux CI runs them with a fake host. VMPal addresses VMs by
//! name, so the template and the clone are names here, never bundle paths.

mod conn_bundle;
#[cfg(target_os = "macos")]
pub(in crate::macos) mod template;
mod verified;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_agent::conn_guest::orbit_instance::OrbitInstance;
use orbit_agent::conn_guest::{self, ENVIRONMENT_PATH};
use orbit_proto::ActionError;
use orbit_proto::instance::{
    AgentHomeFile, INSTANCE_VM_LIMIT_REACHED, INSTANCE_VM_TEMPLATE_UNVERIFIED, VmTemplate,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::cli::{DisplayPreset, GUEST_CONN_PORT, VmpalCommand};
use super::git::{FirstCheckout, Origin, apply_guest_bundle, prepare_host_bundle};
use super::guest::{GUEST_CONN_LAUNCH_AGENT, GUEST_CONN_STATE, GuestFile, GuestVm};
use super::names::{clone_name, is_converge_clone, orbit_clone_instance, validate_template_name};
use super::parse::{
    VmEntry, is_vm_limit_error, orphans, parse_info, parse_list, parse_status, running_templates,
    stopped_identity, templates,
};
use super::ports::MIN_PORT;
use super::{TaskSweep, done};

/// What one `vmpal` run answered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CmdOutput {
    pub(crate) success: bool,
    /// The exit status; `None` when a signal ended the process.
    pub(crate) code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// The host side of the lifecycle. Only hosts that create clones need access to the release.
pub(crate) trait Host {
    /// Runs one `vmpal` subcommand. `Err` means it could not run to an exit status (spawn failure, timeout).
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String>;

    fn conn_sha256(&self) -> Result<String, String> {
        Err("host Conn Server unavailable".into())
    }

    /// The private directory owns the archive until the guest copy finishes.
    fn conn_archive(&self) -> Result<(tempfile::TempDir, std::path::PathBuf), String> {
        Err("host Conn Server archive unavailable".into())
    }

    /// A zip archive of the complete signed app this agent runs from, or the fixed reason there is none.
    fn agent_archive(&self) -> Result<Vec<u8>, &'static str> {
        Err(NOT_SIGNED_APP)
    }

    /// Bounds the host process as well as any timeout inside the VM.
    fn run_until(&self, command: &VmpalCommand, deadline: Instant) -> Result<CmdOutput, String> {
        if Instant::now() >= deadline {
            return Err("timed out".into());
        }
        self.run(command)
    }

    /// Copies `contents` to `guest_path` (relative to the guest account's home) in the running clone `name`, with
    /// `vmpal cp`. The host stages the bytes in a private file that exists only for the copy.
    fn copy_in(&self, name: &str, guest_path: &str, contents: &[u8]) -> Result<CmdOutput, String>;

    /// [`Self::copy_in`], ended at `deadline`.
    fn copy_in_until(
        &self,
        name: &str,
        guest_path: &str,
        contents: &[u8],
        deadline: Instant,
    ) -> Result<CmdOutput, String> {
        if Instant::now() >= deadline {
            return Err("timed out".into());
        }
        self.copy_in(name, guest_path, contents)
    }
}

/// Outside its app bundle the agent's signature is invalid, and macOS kills it.
pub(super) const NOT_SIGNED_APP: &str = "the running agent is not part of a complete signed app";

/// How long one guest command or file copy of the home files or the model delivery may run.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long removing the payload of a failed turn-time file sync may run.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the guest's readiness loop waits for Conn Server, and the `vmpal exec` that runs it.
const CONN_READY_SECS: u32 = 45;
const CONN_READY_TIMEOUT: Duration = Duration::from_secs(60);

/// Names the guest's Conn Server job, whose label is `$1`.
macro_rules! conn_job {
    () => {
        r#"uid=$(/usr/bin/id -u)
domain="gui/$uid"
label=$1
"#
    };
}

/// Restarts the guest's Conn Server job on a fresh state folder, so it starts again with the model environment in place
/// and generates its own environment id and signing keys. `$1` is the job label and
/// `$2` the state folder.
///
/// Every clone of a template starts with the template's state, so two clones would share one environment id and the
/// Hub's unique constraint would refuse the second. Unload the model.env watcher first so its
/// pending kickstart cannot kill the new server. Re-registering the server clears launchd's throttle.
///
/// `$3` = `scrub` seals a template instead: the server stays unloaded, and its state, the Instance files and the
/// managed proxy block that [`INSTALL_FILES`] wrote to `.zshenv` are removed. Remote Control keeps `config.json`, the
/// template's own switch, and the socket launchd listens on.
///
/// `$3` = `keep` restarts a woken clone's server on the state it has, so its environment id, keys and threads survive.
const CONN_RESTART_SCRIPT: &str = concat!(
    "set -eu\n",
    conn_job!(),
    r#"home=${HOME:-$(cd ~ && pwd)}
agents="$home/Library/LaunchAgents"
loaded() { /bin/launchctl print "$domain/$1" >/dev/null 2>&1; }
state=$2
plist="$agents/$label.plist"
reload_label="${label}-reload"
reload_plist="$agents/$reload_label.plist"

unload() {
    /bin/launchctl bootout "$domain/$1" >/dev/null 2>&1 || true
    tries=$2
    while loaded "$1"; do
        [ "$tries" -gt 0 ] || return 1
        /bin/sleep 0.05
        tries=$((tries - 1))
    done
}
bootstrap() {
    tries=20
    while [ "$tries" -gt 0 ]; do
        /bin/launchctl bootstrap "$domain" "$1" 2>/dev/null && return 0
        /bin/sleep 0.05
        tries=$((tries - 1))
    done
    /bin/launchctl bootstrap "$domain" "$1"
}

reload_was_loaded=0
if [ -f "$plist" ]; then
    if [ -f "$reload_plist" ] && loaded "$reload_label"; then
        reload_was_loaded=1
        unload "$reload_label" 60 || { echo "Conn reload job still loaded" >&2; exit 1; }
    fi
    if [ "${3:-}" = scrub ]; then
        unload "$label" 100
    else
        unload "$label" 100 || true
    fi
fi
[ "${3:-}" = keep ] || /bin/rm -rf -- "$state"
if [ "${3:-}" = scrub ]; then
    [ -f "$plist" ] && ! loaded "$label" && ! loaded "$reload_label" || exit 1
    /bin/rm -f -- "$home/.config/orbit/instance" "$home/.config/orbit/model.env" "$home/.codex/config.toml"
    /bin/rm -f -- "$home/.orbit/remote-control/hub.pub" "$home/.orbit/remote-control/instance.json"
    profile="$home/.zshenv"
    if [ -f "$profile" ]; then
        umask 077
        /usr/bin/sed '/^# >>> Orbit proxy >>>$/,/^# <<< Orbit proxy <<<$/d' "$profile" > "$profile.orbit"
        /bin/mv -f "$profile.orbit" "$profile"
        [ -s "$profile" ] || /bin/rm -f "$profile"
    fi
    exit 0
fi
/bin/mkdir -p -m 0700 -- "$state"
if [ ! -f "$plist" ]; then
    exec /bin/launchctl kickstart -k "$domain/$label"
elif loaded "$label"; then
    /bin/launchctl kickstart -k "$domain/$label"
else
    bootstrap "$plist"
    /bin/launchctl kickstart "$domain/$label"
fi
if [ "$reload_was_loaded" = 1 ]; then
    bootstrap "$reload_plist" || true
fi"#
);

/// Starts the guest's Conn Server job unless it already runs. `$1` is the job label.
const CONN_WAKE_SCRIPT: &str = concat!(
    conn_job!(),
    r#"exec /bin/launchctl kickstart "$domain/$label""#
);

/// Waits up to `$2` seconds for the guest's Conn Server to answer its environment document at `$1`, and prints it.
const CONN_READY_SCRIPT: &str = r#"
i=0
while [ "$i" -lt "$2" ]; do
  if body=$(/usr/bin/curl -fsS --max-time 2 "$1"); then printf '%s' "$body"; exit 0; fi
  i=$((i + 1))
  /bin/sleep 1
done
echo "Conn Server did not answer within $2 s" >&2
exit 1
"#;

/// The model environment under the guest account's home. The installer appends `ORBIT_INSTANCE_FILE` to it.
const GUEST_MODEL_ENV: &str = ".config/orbit/model.env";
/// The Instance facts under the guest account's home, in the format Linux writes to `/etc/orbit/instance`. The guest
/// cannot write `/etc` without root, so `model.env` names it by its absolute path in `ORBIT_INSTANCE_FILE`.
const GUEST_INSTANCE_FILE: &str = ".config/orbit/instance";

/// The files a clone's model clients read: the environment, which holds the clone's credential, and Codex's
/// provider configuration, which holds no secret.
pub(crate) struct ModelFiles {
    pub(crate) env: Zeroizing<String>,
    pub(crate) codex_config: String,
}

/// Builds the guest files for the Instance and its optional VMPal address.
pub(crate) type ModelProvider<'a> = dyn Fn(u64, Option<&str>) -> Result<ModelFiles, String> + 'a;

/// What `instance.create` needs besides the `vmpal` CLI.
pub(crate) struct Services<'a> {
    /// Admits the clone's AI forwarder identity and answers its model files.
    pub(crate) model: &'a ModelProvider<'a>,
    /// Reads the Conn Server environment document once through the host port.
    pub(crate) environment: &'a dyn Fn(u16) -> Result<conn_guest::Environment, String>,
    /// The host mirror the checkout is fetched through.
    pub(crate) origin: &'a (dyn Origin + Sync),
    /// The account that owns the VMs, which must read the host bundle.
    pub(crate) owner: Option<u32>,
    /// The agent's state folder, which holds what template refreshes verified.
    pub(crate) state: &'a Path,
    /// The host socket the clone's state link is forwarded into ([`super::link`]); none leaves the clone without one.
    pub(crate) vm_link: Option<&'a std::path::Path>,
}

/// A secret order value. Its `Debug` never shows it, and its memory is cleared when it drops.
#[derive(Clone)]
pub(crate) struct SecretString(Zeroizing<String>);

impl SecretString {
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(<redacted>)")
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self(Zeroizing::new(value)))
    }
}

/// The params of a macOS `instance.create` this module reads. Others are ignored.
#[derive(Debug, Deserialize)]
struct CreateParams {
    instance_id: u64,
    #[serde(default)]
    vm_template: Option<VmTemplate>,
    /// The Linux clone source. Its presence beside `vm_template` is refused.
    #[serde(default)]
    source: Option<Value>,
    /// The repository the workspace checks out; none leaves `/srv/workspace` alone.
    #[serde(default)]
    repository_url: Option<String>,
    /// The GitHub App's read token for the host's fetch. A secret that never enters the guest.
    #[serde(default)]
    source_token: Option<SecretString>,
    /// The branch the task branch starts from; required with `repository_url`.
    #[serde(default)]
    base_branch: Option<String>,
    /// The task branch; none checks out `base_branch` itself.
    #[serde(default)]
    branch: Option<String>,
    /// Files installed under the guest account's `~/.orbit` before anything else runs.
    /// A missing field and `null` both mean none.
    #[serde(default, deserialize_with = "null_to_default")]
    agent_home_files: Vec<AgentHomeFile>,
    /// The Instance's Conn Server, as the Hub sends it for every node: its node port is the host port that
    /// forwards to the guest's Conn Server. Its title is checked but not registered with Conn Server.
    conn: ConnParams,
    /// The guest's Remote Control: the host port that forwards to it and the Hub's public key. Absent for an Instance
    /// created before Remote Control had its own port.
    #[serde(default)]
    remote_control: Option<orbit_proto::remote_control::CreateParam>,
}

/// Reads `null` as the type's default, as the Hub sends it for an empty list.
fn null_to_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

/// The `conn` fields macOS reads. The Instance facts are those Linux renders into `/etc/orbit/instance`; an older
/// Hub's order leaves them out.
#[derive(Debug, Deserialize)]
struct ConnParams {
    port: u16,
    title: String,
    #[serde(default)]
    project_id: Option<u64>,
    #[serde(default)]
    instance_id: Option<u64>,
    #[serde(default)]
    project_slug: Option<String>,
    #[serde(default)]
    instance_name: Option<String>,
    #[serde(default)]
    node_name: Option<String>,
    #[serde(default)]
    url: Option<String>,
}

impl ConnParams {
    /// The guest's `~/`[`GUEST_INSTANCE_FILE`], or `None` without the Instance's ids, as Linux renders it.
    fn orbit_instance_file(&self) -> Option<String> {
        OrbitInstance {
            project_id: self.project_id,
            instance_id: self.instance_id,
            project_slug: self.project_slug.as_deref(),
            project_name: &self.title,
            instance_name: self.instance_name.as_deref(),
            node_name: self.node_name.as_deref(),
            url: self.url.as_deref(),
        }
        .file()
    }
}

impl CreateParams {
    /// The checkout the order asks for, or `None` without a repository.
    fn checkout(&self) -> Result<Option<FirstCheckout<'_>>, ActionError> {
        let Some(repository_url) = self.repository_url.as_deref() else {
            return Ok(None);
        };
        let base_branch = self
            .base_branch
            .as_deref()
            .ok_or_else(|| invalid("base_branch is required with repository_url"))?;
        Ok(Some(FirstCheckout {
            repository_url,
            token: self.source_token.as_ref().map(SecretString::expose),
            base_branch,
            branch: self.branch.as_deref().unwrap_or(base_branch),
        }))
    }
}

/// The params of a macOS `instance.wake_task`.
#[derive(Debug, Deserialize)]
struct WakeTaskParams {
    instance_id: u64,
    /// The current files of the task's [`CreateParams::agent_home_files`].
    agent_home_files: Vec<AgentHomeFile>,
}

#[derive(Debug, Deserialize)]
struct DestroyParams {
    instance_id: u64,
}

fn invalid(detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded("validation.failed", detail)
}

fn failed(phase: &str, detail: impl std::fmt::Display) -> ActionError {
    ActionError::from_parts(detail.to_string(), None, Some(phase.to_owned()))
}

fn check_home_files(files: &[AgentHomeFile]) -> Result<(), ActionError> {
    if files
        .iter()
        .all(|file| AgentHomeFile::valid_path(&file.path))
    {
        Ok(())
    } else {
        Err(invalid(
            "agent bootstrap paths must be relative to ~/.orbit",
        ))
    }
}

/// What a failed run says, for an error message.
pub(super) fn describe(output: &CmdOutput) -> String {
    let text = if output.stderr.trim().is_empty() {
        output.stdout.trim()
    } else {
        output.stderr.trim()
    };
    if text.is_empty() {
        "no output".into()
    } else {
        text.chars().take(500).collect()
    }
}

/// How a failed run ended, for an error message.
pub(super) fn ended(code: Option<i32>, signal: Option<i32>) -> String {
    match (code, signal) {
        (Some(code), _) => format!("exit {code}"),
        (_, Some(signal)) => format!("signal {signal}"),
        _ => "no exit status".into(),
    }
}

/// Why a run has no exit status, as fixed text: the error itself may hold anything.
pub(super) fn run_failure(error: &str) -> &'static str {
    match error {
        "timed out" => "timed out",
        "cancelled" => "cancelled",
        _ if error.starts_with("cannot start:") => "spawn failed",
        _ if error.starts_with("cannot wait:") => "wait failed",
        _ if error.starts_with("cannot stage ") => "staging failed",
        _ => "execution failed",
    }
}

/// `instance.create`: the phases the module note lists, from the template clone to a ready Conn Server.
///
/// A clone left by an earlier attempt of this Instance is removed first, so a redelivery after an interrupted run
/// starts clean. Every failure removes the clone before it returns; Apple's VM limit returns
/// [`INSTANCE_VM_LIMIT_REACHED`]. Answers `{container, address, branch, commit, conn: {environment_id}}` as the
/// Linux create does, with `platform`, `template`, `network` and `host_port`.
///
/// # Errors
/// `validation.failed` for params the chart refuses, [`INSTANCE_VM_TEMPLATE_UNVERIFIED`] before the clone when no
/// refresh verified the template with the provider CLIs the order names, [`INSTANCE_VM_LIMIT_REACHED`] at the host's VM limit, and an
/// uncoded failure with the phase (`clone`, `network`, `start`, `home`, `model`, `conn`, `checkout`, `cleanup`) for anything else.
pub(crate) fn create(
    host: &dyn Host,
    services: &Services<'_>,
    params: &Value,
) -> Result<Value, ActionError> {
    let mut phases = json!({});
    let started = Instant::now();
    // The order carries a token: a malformed one is named, never echoed.
    let params: CreateParams = super::git::parse("instance.create", params)?;
    let template = match (&params.vm_template, &params.source) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "instance.create takes either source or vm_template, not both",
            ));
        }
        (None, _) => return Err(invalid("vm_template is required on a macOS node")),
        (Some(template), None) => template,
    };
    validate_template_name(&template.name)?;
    if template.name.starts_with(super::names::PROVIDER_PREFIX) {
        return Err(invalid("reserved maintenance VM"));
    }
    let host_port = params.conn.port;
    if host_port < MIN_PORT {
        return Err(invalid(format!(
            "conn.port must be {MIN_PORT} or higher: the host binds it without privilege"
        )));
    }
    if !conn_guest::text(&params.conn.title) {
        return Err(invalid("conn.title is not a title"));
    }
    if let Some(remote_control) = &params.remote_control {
        if remote_control.port < MIN_PORT || remote_control.port == host_port {
            return Err(invalid(format!(
                "remote_control.port must be {MIN_PORT} or higher and not conn.port"
            )));
        }
        if i64::try_from(params.instance_id).is_err() {
            return Err(invalid("instance_id is out of range"));
        }
        if remote_control.public_key().is_none() {
            return Err(invalid(
                "remote_control.hub_public_key must be a 32-byte key in unpadded base64url",
            ));
        }
    }
    check_home_files(&params.agent_home_files)?;
    let checkout = params.checkout()?;
    let name = clone_name(params.instance_id);

    let listed = list(host).map_err(|e| failed("clone", e))?;
    let Some(source) = listed.iter().find(|vm| vm.name == template.name) else {
        return Err(invalid(format!(
            "vm template {} does not exist on this node",
            template.name
        )));
    };
    // A running template's disk is still changing, so a clone of it would not be the sealed template.
    if !source.is_stopped() {
        return Err(failed(
            "clone",
            format!(
                "vm template {} is {}, not stopped: only a stopped template is cloned",
                template.name,
                source.state.as_deref().unwrap_or("in an unknown state")
            ),
        ));
    }
    if listed.iter().any(|vm| vm.name == name) {
        remove_clone(host, &name)
            .map_err(|e| failed("cleanup", format!("cannot clear an earlier clone: {e}")))?;
    }
    // The guest's first turn runs the CLIs on this disk, so a report the Hub read earlier is not enough. The VM lock
    // keeps a refresh from replacing the disk before the clone.
    if let Some(approved) = &template.provider_clis
        && stopped_identity(&listed, &template.name)
            .and_then(|disk| verified::read(services.state, &template.name, disk))
            .as_ref()
            != Some(approved)
    {
        return Err(ActionError::coded(
            INSTANCE_VM_TEMPLATE_UNVERIFIED,
            format!(
                "vm template {} is not verified with the approved provider CLIs: refresh it first",
                template.name
            ),
        ));
    }

    let rollback = |error: ActionError| {
        // The mirror holds the repository's data and outlives no failed create.
        services.origin.remove(params.instance_id);
        match remove_clone(host, &name) {
            Ok(()) => error,
            Err(cleanup) if error.code() == INSTANCE_VM_LIMIT_REACHED => failed(
                "cleanup",
                format!("the host is at its VM limit and the clone is still there: {cleanup}"),
            ),
            Err(cleanup) => failed(
                "cleanup",
                format!("{}; the clone is still there: {cleanup}", error.message()),
            ),
        }
    };

    phases["prepare"] = done(started.elapsed());
    let started = Instant::now();
    let clone = VmpalCommand::Clone {
        template: template.name.clone(),
        clone: name.clone(),
    };
    checked(host, &clone).map_err(|e| rollback(failed("clone", e)))?;
    phases["clone"] = done(started.elapsed());
    let started = Instant::now();
    // A task VM's display matches the Conn screen view's default size, so the streamed desktop needs no scaling.
    let configure = VmpalCommand::Configure {
        name: name.clone(),
        host_port,
        remote_control: params.remote_control.as_ref().map(|rc| rc.port),
        vm_link: services
            .vm_link
            .map(|socket| socket.to_string_lossy().into_owned()),
        display: Some(DisplayPreset::Retina1440x900),
    };
    checked(host, &configure)
        .and_then(|_| isolate(host, &name))
        .map_err(|e| rollback(failed("network", e)))?;
    phases["network"] = done(started.elapsed());

    let (address, environment, commit) = std::thread::scope(|scope| {
        let worker = checkout
            .as_ref()
            .map(|source| {
                let origin = services.origin;
                let owner = services.owner;
                let instance_id = params.instance_id;
                std::thread::Builder::new()
                    .name("vmpal-git".into())
                    .spawn_scoped(scope, move || {
                        prepare_host_bundle(origin, owner, instance_id, source)
                    })
            })
            .transpose()
            .map_err(|e| failed("checkout", e))?;

        let guest = start_guest(host, services, &params, &name, &mut phases);
        let started = Instant::now();
        // Always join before rollback can remove the mirror. A guest failure takes precedence.
        let prepared = worker.map(|handle| {
            handle
                .join()
                .unwrap_or_else(|_| Err("host Git preparation panicked".into()))
        });
        let (address, restart, release) = guest?;
        let commit = match prepared {
            Some(bundle) => {
                let commit = bundle
                    .and_then(|bundle| apply_guest_bundle(host, bundle))
                    .map_err(|e| failed("checkout", e))?;
                phases["checkout"] = done(started.elapsed());
                Some(commit)
            }
            None => None,
        };
        let started = Instant::now();
        let environment =
            verify_conn_ready(host, &name, host_port, services).map_err(|e| failed("conn", e))?;
        release
            .verify_running(host, &name)
            .map_err(|e| failed("conn", e))?;
        phases["conn"] = conn_phase(&name, restart, started.elapsed());
        Ok((address, environment, commit))
    })
    .map_err(rollback)?;
    let branch = checkout.as_ref().map(|source| source.branch);

    let mut conn = json!({"environment_id": environment.id});
    if let Some(version) = environment.version {
        conn["version"] = json!(version);
    }
    Ok(json!({
        "platform": "macos",
        "container": name,
        "template": template.name,
        "network": "shared",
        "address": address,
        "host_port": host_port,
        "remote_control": params.remote_control.as_ref().map(|rc| json!({"port": rc.port})),
        "branch": branch,
        "commit": commit,
        "conn": conn,
        "phases": phases,
    }))
}

/// Proves the clone shares nothing with the host before it boots: `Configure` turned the clipboard and drag-and-drop
/// off, and each shared folder `info` lists is removed. `info` must then show no clipboard, no drag-and-drop and no
/// shared folder; anything else fails closed.
fn isolate(host: &dyn Host, name: &str) -> Result<(), String> {
    let info = VmpalCommand::Info {
        name: name.to_owned(),
    };
    let posture = parse_info(&checked(host, &info)?.stdout)?;
    if posture.is_isolated() {
        return Ok(());
    }
    for folder in posture.shared_folders {
        checked(
            host,
            &VmpalCommand::Unshare {
                name: name.to_owned(),
                folder,
            },
        )?;
    }
    let posture = parse_info(&checked(host, &info)?.stdout)?;
    if posture.is_isolated() {
        Ok(())
    } else {
        Err(format!(
            "the clone still shares with the host (clipboard {}, drag-and-drop {}, shared folders {})",
            posture.clipboard,
            posture.drag_and_drop,
            posture.shared_folders.len()
        ))
    }
}

fn start_vm(host: &dyn Host, name: &str, retry_ms: &[u64]) -> Result<(), ActionError> {
    let start = VmpalCommand::Start {
        name: name.to_owned(),
    };
    let mut delays = retry_ms.iter();
    loop {
        let output = host
            .run(&start)
            .map_err(|e| failed("start", format!("vmpal start did not run: {e}")))?;
        if output.success {
            return Ok(());
        }
        if is_vm_limit_error(&output.stdout, &output.stderr) {
            return Err(ActionError::coded(
                INSTANCE_VM_LIMIT_REACHED,
                "the host is at its virtual machine limit",
            )
            .with_step("start"));
        }
        if (output.stdout.contains("didn't start") || output.stderr.contains("didn't start"))
            && let Some(&delay) = delays.next()
        {
            std::thread::sleep(Duration::from_millis(delay));
            continue;
        }
        return Err(failed(
            "start",
            format!("vmpal start failed: {}", describe(&output)),
        ));
    }
}

/// Boot and configure the guest while the host prepares the optional Git bundle.
fn start_guest(
    host: &dyn Host,
    services: &Services<'_>,
    params: &CreateParams,
    name: &str,
    phases: &mut Value,
) -> Result<(Option<String>, Duration, conn_bundle::Release), ActionError> {
    let started = Instant::now();
    start_vm(host, name, &[])?;
    let status = match checked(
        host,
        &VmpalCommand::Status {
            name: name.to_owned(),
        },
    ) {
        Ok(output) => parse_status(&output.stdout),
        Err(e) => return Err(failed("start", e)),
    };
    let address = match status {
        Ok(status) if !status.running => {
            return Err(failed("start", "the VM is not running after vmpal start"));
        }
        Ok(status) => status.address,
        Err(e) => {
            tracing::warn!(error = %e, vm = %name, "VM status unreadable");
            None
        }
    };

    phases["start"] = done(started.elapsed());
    install_guest_files(host, services, params, address.as_deref(), phases)?;
    let started = Instant::now();
    let release = conn_bundle::sync(host, params.instance_id).map_err(|e| failed("conn", e))?;
    phases["conn_bundle"] = done(started.elapsed());
    phases["conn_bundle"]["copied"] = json!(release.copied);
    let started = Instant::now();
    restart_conn(host, name, ConnState::Fresh).map_err(|e| failed("conn", e))?;
    Ok((address, started.elapsed(), release))
}

fn conn_phase(name: &str, restart: Duration, ready: Duration) -> Value {
    tracing::info!(
        vm = name,
        restart_ms = restart.as_millis(),
        ready_ms = ready.as_millis(),
        "Conn Server ready"
    );
    done(restart + ready)
}

/// One guest command, without a shell, in the guest account's home.
fn guest_command(name: &str, timeout: Duration, command: &[&str]) -> VmpalCommand {
    VmpalCommand::Exec {
        name: name.to_owned(),
        cwd: None,
        timeout,
        command: command.iter().map(|part| (*part).to_owned()).collect(),
    }
}

/// Only these public settings are exported to shells and the GUI session.
fn proxy_environment() -> String {
    let origin = format!("http://{}", super::INTERNET);
    let bypass = orbit_proxy::no_proxy(&super::BRIDGE.to_string());
    format!(
        "HTTP_PROXY={origin}\nHTTPS_PROXY={origin}\nhttp_proxy={origin}\nhttps_proxy={origin}\nNO_PROXY={bypass}\nno_proxy={bypass}\n"
    )
}

/// The guest's Conn Server takes QUIC on its shared-network address, and from the host bridge alone: the private
/// route's UDP relay ([`super::route`]) sends from there.
fn conn_quic_environment() -> String {
    format!(
        "CONN_QUIC_HOST={}\nCONN_QUIC_ALLOW_PEER={}\n",
        std::net::Ipv4Addr::UNSPECIFIED,
        super::BRIDGE
    )
}

/// Only host-validated paths, modes and byte counts enter argv. Read the concatenated bytes from
/// the unlinked file, replacing each destination without writing through a symlink or hard link.
/// Exit 70 identifies a home file failure, 71 a model file failure.
///
/// The .zshenv payload contains just the public proxy variables. Reuse those for launchd and
/// append them to model.env ($2), then add the absolute Instance file path when $3 is present.
const INSTALL_FILES: &str = r#"set -eu
PATH=/usr/bin:/bin
umask 077
payload=$1
env_file=$2
instance_file=$3
shift 3
nl='
'
tmp=
status=1
trap 'rm -f -- "$payload" ${tmp:+"$tmp"}; exit "$status"' EXIT
[ -f "$payload" ] && [ ! -L "$payload" ] || exit 1
exec 3< "$payload"
rm -f -- "$payload"
while [ "$#" -gt 0 ]; do
  case "$1" in .orbit/*) status=70 ;; *) status=71 ;; esac
  rest=$1
  dir=.
  while [ "${rest#*/}" != "$rest" ]; do
    dir=$dir/${rest%%/*}
    rest=${rest#*/}
    [ ! -L "$dir" ]
    [ -d "$dir" ] || mkdir -m 0700 "$dir"
    chmod 0700 "$dir"
  done
  [ ! -L "$1" ]
  [ ! -e "$1" ] || [ -f "$1" ]
  tmp=$(mktemp ./orbit-install.XXXXXXXX)
  if [ "$3" -gt 0 ]; then
    dd bs="$3" count=1 <&3 > "$tmp" 2>/dev/null
    [ "$(wc -c < "$tmp")" -eq "$3" ]
  fi
  if [ "$1" = .zshenv ]; then
    proxy=$(cat "$tmp")
    if [ -f "$1" ]; then
      awk '
        /^# >>> Orbit proxy >>>$/ { if (managed) exit 1; managed=1; next }
        /^# <<< Orbit proxy <<<$/ { if (!managed) exit 1; managed=0; next }
        !managed
        END { if (managed) exit 1 }
      ' "$1" > "$tmp"
    else
      : > "$tmp"
    fi
    echo '# >>> Orbit proxy >>>' >> "$tmp"
    while IFS='=' read -r key value; do
      printf 'export %s=%s\n' "$key" "$value" >> "$tmp"
      /bin/launchctl setenv "$key" "$value" </dev/null
    done <<EOF
$proxy
EOF
    echo '# <<< Orbit proxy <<<' >> "$tmp"
  elif [ "$1" = "$env_file" ]; then
    printf '%s\n' "$proxy" >> "$tmp"
  fi
  if [ "$1" = "$env_file" ] && [ -n "$instance_file" ]; then
    home=$(pwd -P)
    case "$home" in /*) ;; *) false ;; esac
    case "$home" in *"$nl"*) false ;; esac
    printf 'ORBIT_INSTANCE_FILE=%s/%s\n' "$home" "$instance_file" >> "$tmp"
  fi
  chmod "$2" "$tmp"
  mv -f "$tmp" "$1"
  tmp=
  shift 3
done
status=0
"#;

/// Prints the path of each `<path> <mode> <SHA-256>` triple whose file or folders under the guest account's home differ,
/// and changes nothing. Exit 70 refuses a link, or anything but a file or folder, in the place of one.
const STALE_FILES: &str = r#"set -eu
PATH=/usr/bin:/bin
user=$(id -u)
# `find` follows no link and compares the exact mode, on macOS and Linux alike.
held() { [ -n "$(find "$1" -prune -type "$2" -perm "$3" -user "$user" 2>/dev/null)" ]; }
while [ "$#" -gt 0 ]; do
  current=1
  rest=$1
  dir=.
  while [ "${rest#*/}" != "$rest" ]; do
    dir=$dir/${rest%%/*}
    rest=${rest#*/}
    [ ! -L "$dir" ] || exit 70
    [ ! -e "$dir" ] || [ -d "$dir" ] || exit 70
    held "$dir" d 0700 || current=
  done
  [ ! -L "$1" ] || exit 70
  [ ! -e "$1" ] || [ -f "$1" ] || exit 70
  if [ -n "$current" ] && held "$1" f "$2"; then
    sum=$(shasum -a 256 < "$1" 2>/dev/null)
    [ "${sum%% *}" = "$3" ] || current=
  else
    current=
  fi
  [ -n "$current" ] || printf '%s\n' "$1"
  shift 3
done
"#;

/// Succeeds when every file, given as its path, mode and SHA-256, is installed as named.
const FILES_CURRENT: &str = r#"set -eu
while [ "$#" -gt 0 ]; do
  [ -f "$1" ] && [ ! -L "$1" ] || exit 1
  [ -n "$(/usr/bin/find "$1" -prune -perm "$2")" ] || exit 1
  hash=$(/usr/bin/shasum -a 256 < "$1")
  [ "${hash%% *}" = "$3" ] || exit 1
  shift 3
done
"#;

/// The files one [`INSTALL_FILES`] run installs: their paths, modes and sizes, and their concatenated bytes.
struct Transfer {
    file: GuestFile,
    command: Vec<String>,
    payload: Zeroizing<Vec<u8>>,
}

impl Transfer {
    /// `bytes` is the size of all contents, so a payload that holds a secret never moves. `instance_path` is empty
    /// without an Instance facts file.
    fn new(instance_path: &str, bytes: usize) -> Self {
        let file = GuestFile::new("install");
        let command = [
            "/bin/sh",
            "-c",
            INSTALL_FILES,
            "orbit-guest",
            file.name(),
            GUEST_MODEL_ENV,
            instance_path,
        ]
        .map(String::from)
        .into();
        Self {
            file,
            command,
            payload: Zeroizing::new(Vec::with_capacity(bytes)),
        }
    }

    fn append(&mut self, path: &str, mode: &str, content: &str) {
        self.command
            .extend([path.to_owned(), mode.to_owned(), content.len().to_string()]);
        self.payload.extend_from_slice(content.as_bytes());
    }

    /// Copies the payload into the clone of `instance` and installs it. A failed transfer is reported as `phase`.
    ///
    /// # Errors
    /// Fixed text and an exit status or signal only, never VMPal's or the guest's output: the payload holds secrets, and
    /// either could echo them.
    fn install(self, host: &dyn Host, instance: u64, phase: &str) -> Result<(), ActionError> {
        let name = clone_name(instance);
        let delivery_failed = |message: &str| {
            // A partial copy or failed spawn may never reach the trap.
            let _ = host.run(&guest_command(
                &name,
                DELIVERY_TIMEOUT,
                &["/bin/rm", "-f", "--", self.file.name()],
            ));
            failed(phase, message)
        };
        let reason = match host.copy_in(&name, self.file.name(), &self.payload) {
            Ok(out) if out.success => None,
            Ok(out) => Some(ended(out.code, out.signal)),
            Err(error) => Some(run_failure(&error).to_owned()),
        };
        if let Some(reason) = reason {
            return Err(delivery_failed(&format!(
                "cannot copy guest files: vmpal cp failed: {reason}"
            )));
        }
        drop(self.payload);
        match GuestVm::new(host, instance).exec_in_home(self.command, DELIVERY_TIMEOUT) {
            Ok(out) if out.success => Ok(()),
            Ok(out) if out.code == Some(70) => Err(failed("home", "cannot install home files")),
            Ok(out) if out.code == Some(71) => Err(failed("model", "cannot install model files")),
            _ => Err(delivery_failed("cannot run guest file installer")),
        }
    }
}

/// Makes `files` current under the home of the guest account of a running clone, before a turn. A read-only check comes
/// first, so files that already match cost one guest command and no copy. Each other file is replaced whole
/// ([`INSTALL_FILES`]). Conn Server is not restarted.
///
/// # Errors
/// Fixed text only, never the guest's output or a file's content.
pub(super) fn sync_home_files(
    host: &dyn Host,
    instance: u64,
    files: &[AgentHomeFile],
    deadline: Instant,
) -> Result<(), String> {
    use sha2::{Digest as _, Sha256};

    if !files
        .iter()
        .all(|file| AgentHomeFile::valid_path(&file.path))
    {
        return Err("agent home paths must be relative to ~/.orbit".into());
    }
    let name = clone_name(instance);
    let run = |command: Vec<String>| {
        // VMPal counts whole seconds. `deadline` still ends the host's side.
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .clamp(Duration::from_secs(1), DELIVERY_TIMEOUT);
        host.run_until(
            &VmpalCommand::Exec {
                name: name.clone(),
                cwd: None,
                timeout,
                command,
            },
            deadline,
        )
    };

    let mut check = ["/bin/sh", "-c", STALE_FILES, "orbit-guest"]
        .map(String::from)
        .to_vec();
    for file in files {
        check.extend([
            file.path.clone(),
            file.mode().to_owned(),
            format!("{:x}", Sha256::digest(&file.content)),
        ]);
    }
    let listed = match run(check) {
        Ok(out) if out.success => out.stdout,
        Ok(out) if out.code == Some(70) => {
            return Err("a link or special file is in the place of a file under ~/.orbit".into());
        }
        _ => return Err("cannot check the files under ~/.orbit in the guest".into()),
    };
    let stale: Vec<_> = files
        .iter()
        .filter(|file| listed.lines().any(|path| path == file.path))
        .collect();
    if stale.is_empty() {
        return Ok(());
    }

    let mut transfer = Transfer::new("", stale.iter().map(|file| file.content.len()).sum());
    for file in stale {
        transfer.append(&file.path, file.mode(), &file.content);
    }
    let payload = transfer.file.name();
    let error = if host
        .copy_in_until(&name, payload, &transfer.payload, deadline)
        .is_ok_and(|out| out.success)
    {
        match run(transfer.command) {
            Ok(out) if out.success => return Ok(()),
            _ => "cannot install the files under ~/.orbit in the guest",
        }
    } else {
        "cannot copy the files for ~/.orbit to the guest"
    };
    // The installer removes the payload itself, unless it never ran.
    let _ = host.run_until(
        &guest_command(&name, CLEANUP_TIMEOUT, &["/bin/rm", "-f", "--", payload]),
        Instant::now() + CLEANUP_TIMEOUT,
    );
    Err(error.into())
}

fn install_guest_files(
    host: &dyn Host,
    services: &Services<'_>,
    params: &CreateParams,
    address: Option<&str>,
    phases: &mut Value,
) -> Result<(), ActionError> {
    let started = Instant::now();
    let model = (services.model)(params.instance_id, address).map_err(|e| failed("model", e))?;
    let instance_file = params.conn.orbit_instance_file();
    let has_model = !model.env.is_empty() || !model.codex_config.is_empty();
    let instance_path = if instance_file.is_some() {
        GUEST_INSTANCE_FILE
    } else {
        ""
    };
    let proxy = proxy_environment();
    let model_env = Zeroizing::new(format!("{}{}", *model.env, conn_quic_environment()));
    let home = Instant::now();
    let remote_control = remote_control_files(params);
    let bytes = params
        .agent_home_files
        .iter()
        .map(|f| f.content.len())
        .chain(remote_control.iter().map(|(_, content)| content.len()))
        .sum::<usize>();
    let mut transfer = Transfer::new(
        instance_path,
        bytes
            + proxy.len()
            + model_env.len()
            + model.codex_config.len()
            + instance_file.as_ref().map_or(0, String::len),
    );
    for entry in &params.agent_home_files {
        transfer.append(&entry.path, entry.mode(), &entry.content);
    }
    for (path, content) in &remote_control {
        transfer.append(path, "0600", content);
    }
    let home = home.elapsed();
    let has_home = !params.agent_home_files.is_empty() || !remote_control.is_empty();
    if has_model {
        // Before the environment that names it, so the file exists once `ORBIT_INSTANCE_FILE` does.
        if let Some(content) = &instance_file {
            transfer.append(GUEST_INSTANCE_FILE, "0644", content);
        }
        transfer.append(".zshenv", "0600", &proxy);
        transfer.append(GUEST_MODEL_ENV, "0600", &model_env);
        transfer.append(".codex/config.toml", "0644", &model.codex_config);
    } else if !has_home {
        return Ok(());
    }

    let phase = if has_home { "home" } else { "model" };
    transfer.install(host, params.instance_id, phase)?;
    // Count the shared transfer once, with model admission when present.
    if has_home {
        phases["home"] = done(if has_model { home } else { started.elapsed() });
    }
    if has_model {
        phases["model"] = done(started.elapsed() - home);
    }
    Ok(())
}

/// The guest's Remote Control files, when the order reserves Remote Control: the Hub's public key and the Instance's
/// identity, as paths under the guest account's home and their contents. Neither is a secret.
fn remote_control_files(params: &CreateParams) -> Vec<(&'static str, String)> {
    use orbit_proto::remote_control::{HUB_KEY_PATH, INSTANCE_FILE_PATH, InstanceFile};
    let Some(remote_control) = &params.remote_control else {
        return Vec::new();
    };
    // `create` refused an id beyond `i64` before anything ran.
    let instance = InstanceFile {
        instance_id: i64::try_from(params.instance_id).unwrap_or_default(),
    };
    vec![
        (HUB_KEY_PATH, remote_control.hub_key_file()),
        (
            INSTANCE_FILE_PATH,
            format!(
                "{}\n",
                serde_json::to_string(&instance).expect("an instance file serializes")
            ),
        ),
    ]
}

/// The state a restarted Conn Server finds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ConnState {
    /// A new clone's: empty, so the server generates its own environment id.
    Fresh,
    /// A woken clone's own.
    Kept,
}

/// Restart Conn Server so it reads the model environment and runs the installed bundle.
fn restart_conn(host: &dyn Host, name: &str, state: ConnState) -> Result<(), String> {
    let mut command = vec![
        "/bin/sh",
        "-c",
        CONN_RESTART_SCRIPT,
        "orbit-guest",
        GUEST_CONN_LAUNCH_AGENT,
        GUEST_CONN_STATE,
    ];
    if state == ConnState::Kept {
        command.push("keep");
    }
    checked(host, &guest_command(name, DELIVERY_TIMEOUT, &command))
        .map_err(|e| format!("cannot restart Conn Server: {e}"))?;
    Ok(())
}

/// Verify that the host forward reaches the server that answered inside the clone.
fn verify_conn_ready(
    host: &dyn Host,
    name: &str,
    host_port: u16,
    services: &Services<'_>,
) -> Result<conn_guest::Environment, String> {
    let inside = guest_environment(host, name, CONN_READY_SECS)?;
    let forward = (services.environment)(host_port)?;
    if forward.id != inside.id {
        return Err(format!(
            "conn.forward_mismatch: 127.0.0.1:{host_port} answers another Conn Server than {name}"
        ));
    }
    Ok(forward)
}

/// The environment the clone's Conn Server names inside the guest, waiting up to `secs` seconds for it to answer. Only
/// this read, through `vmpal exec`, proves which server a host port reaches.
///
/// # Errors
/// `conn.unready` when it does not answer or names no environment.
pub(crate) fn guest_environment(
    host: &dyn Host,
    name: &str,
    secs: u32,
) -> Result<conn_guest::Environment, String> {
    let url = format!("http://127.0.0.1:{GUEST_CONN_PORT}{ENVIRONMENT_PATH}");
    let timeout = CONN_READY_TIMEOUT.max(Duration::from_secs(u64::from(secs) + 15));
    let output = checked(
        host,
        &guest_command(
            name,
            timeout,
            &[
                "/bin/bash",
                "-c",
                CONN_READY_SCRIPT,
                "orbit-guest",
                &url,
                &secs.to_string(),
            ],
        ),
    )
    .map_err(|e| format!("conn.unready: {e}"))?;
    conn_guest::parse_environment(200, output.stdout.trim())
}

fn power_instance(params: &Value) -> Result<u64, ActionError> {
    params["instance_id"]
        .as_u64()
        .ok_or_else(|| invalid("missing or invalid instance_id"))
}

fn stop_vm(host: &dyn Host, name: &str) -> Result<(), String> {
    let stop = VmpalCommand::Stop {
        name: name.to_owned(),
        force: false,
    };
    if let Err(error) = checked(host, &stop) {
        // A stopped VM has no status JSON. Confirm it in inventory before accepting a failed stop.
        if !list(host)?
            .iter()
            .any(|vm| vm.name == name && vm.is_stopped())
        {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn sleep(
    host: &dyn Host,
    routes: &super::Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let instance = power_instance(params)?;
    let name = clone_name(instance);
    // Stop accepting connections before VMPal can release the loopback forwards.
    routes.close(instance);
    stop_vm(host, &name).map_err(|e| failed("stop", e))?;
    Ok(json!({"platform": "macos", "clone": name, "stopped": true}))
}

/// `instance.wake`: starts the clone on the disk it slept with, and publishes its private routes once its own Conn
/// Server answers.
pub(super) fn wake(
    host: &dyn Host,
    ports: &super::Ports,
    routes: &super::Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    wake_with(host, ports, routes, power_instance(params)?, None)
}

/// `instance.wake_task`: [`wake`] that also brings the review tools up to date ([`refresh_review_tools`]) before it
/// answers. Its success tells the Hub that a reviewer can be dispatched.
///
/// # Errors
/// `validation.failed` for bad params or no files, and those of [`wake_with`].
pub(super) fn wake_task(
    host: &dyn Host,
    ports: &super::Ports,
    routes: &super::Routes,
    params: &Value,
) -> Result<Value, ActionError> {
    let params: WakeTaskParams = super::git::parse("instance.wake_task", params)?;
    check_home_files(&params.agent_home_files)?;
    if params.agent_home_files.is_empty() {
        return Err(invalid("agent_home_files names no file"));
    }
    let files = Some(params.agent_home_files.as_slice());
    wake_with(host, ports, routes, params.instance_id, files)
}

/// # Errors
/// [`INSTANCE_VM_LIMIT_REACHED`] at the host's VM limit, and `conn.unready` when the
/// clone cannot take a turn, after it was stopped again.
fn wake_with(
    host: &dyn Host,
    ports: &super::Ports,
    routes: &super::Routes,
    instance: u64,
    files: Option<&[AgentHomeFile]>,
) -> Result<Value, ActionError> {
    let name = clone_name(instance);
    let reservation = ports
        .reservation(instance)
        .filter(|_| !ports.tearing_down(instance))
        .ok_or_else(|| {
            ActionError::coded("conn.unready", "no live Conn reservation for this instance")
        })?;

    // Immediately after a graceful stop, VMPal can still be releasing the VM.
    start_vm(host, &name, &[250, 500, 1000])?;
    let ready = woken_address(host, &name).and_then(|address| {
        let release = files
            .map(|files| refresh_review_tools(host, instance, files))
            .transpose()?;
        if wake_environment(host, &name)?.id != reservation.environment {
            return Err("the guest names a different Conn environment".into());
        }
        if let Some(release) = release {
            release.verify_running(host, &name).map_err(conn_outdated)?;
        }
        super::open_private_routes(routes, instance, &reservation)?;
        Ok(address)
    });
    let address = ready.map_err(|error| {
        // Hub still accounts this instance as asleep. Release the slot even on partial publication.
        routes.close(instance);
        if let Err(stop_error) = stop_vm(host, &name) {
            tracing::warn!(instance, %stop_error, "could not stop VM after failed wake");
        }
        ActionError::coded("conn.unready", error.trim_start_matches("conn.unready: "))
    })?;
    Ok(json!({"platform": "macos", "clone": name, "running": true, "address": address}))
}

/// The address of the clone, which runs.
fn woken_address(host: &dyn Host, name: &str) -> Result<Option<String>, String> {
    let status = checked(
        host,
        &VmpalCommand::Status {
            name: name.to_owned(),
        },
    )?;
    let status = parse_status(&status.stdout)?;
    if !status.running {
        return Err("the VM is not running after vmpal start".into());
    }
    Ok(status.address)
}

/// Brings the woken clone's receipt helper and Conn Server, which offers the review tool, up to date with `files` and
/// the host's release. What is current stays as it is. A replaced server restarts on its own state.
fn refresh_review_tools(
    host: &dyn Host,
    instance: u64,
    files: &[AgentHomeFile],
) -> Result<conn_bundle::Release, String> {
    let helper = !files_current(host, instance, files);
    if helper {
        let mut transfer = Transfer::new("", files.iter().map(|file| file.content.len()).sum());
        for file in files {
            transfer.append(&file.path, file.mode(), &file.content);
        }
        transfer.install(host, instance, "home").map_err(|e| {
            format!(
                "the receipt helper is out of date: {}. Check ~/.orbit in the task VM.",
                e.message()
            )
        })?;
    }
    let release = conn_bundle::sync(host, instance).map_err(conn_outdated)?;
    if release.copied {
        restart_conn(host, &clone_name(instance), ConnState::Kept)?;
    }
    if helper || release.copied {
        tracing::info!(
            instance,
            helper,
            conn_server = release.copied,
            "Review tools brought up to date"
        );
    }
    Ok(release)
}

fn conn_outdated(reason: &str) -> String {
    format!(
        "the review tool is out of date: {reason}. Check the released Conn Server on this Mac and in the task VM."
    )
}

/// Whether the guest holds exactly `files`. An unreadable guest counts as outdated: the install then reports why.
fn files_current(host: &dyn Host, instance: u64, files: &[AgentHomeFile]) -> bool {
    use sha2::{Digest, Sha256};
    let mut command = ["/bin/sh", "-c", FILES_CURRENT, "orbit-guest"]
        .map(String::from)
        .to_vec();
    for file in files {
        command.extend([
            file.path.clone(),
            file.mode().to_owned(),
            format!("{:x}", Sha256::digest(&file.content)),
        ]);
    }
    GuestVm::new(host, instance)
        .exec_in_home(command, DELIVERY_TIMEOUT)
        .is_ok_and(|output| output.success)
}

fn wake_environment(host: &dyn Host, name: &str) -> Result<conn_guest::Environment, String> {
    guest_environment(host, name, 5).or_else(|_| {
        // Unlike create, wake must preserve Conn's state and signing keys. Without -k a running job is left alone.
        let kickstart = guest_command(
            name,
            Duration::from_secs(10),
            &[
                "/bin/sh",
                "-c",
                CONN_WAKE_SCRIPT,
                "orbit-guest",
                GUEST_CONN_LAUNCH_AGENT,
            ],
        );
        let _ = host.run(&kickstart);
        guest_environment(host, name, CONN_READY_SECS)
    })
}

/// `instance.destroy`: turns the VM off and deletes it, then deletes the Instance's host mirror. A VM already gone is
/// progress.
///
/// # Errors
/// `validation.failed` for bad params, and an uncoded failure with phase `cleanup` while the VM remains.
pub(crate) fn destroy(
    host: &dyn Host,
    origin: &dyn Origin,
    params: &Value,
) -> Result<Value, ActionError> {
    let params: DestroyParams = serde_json::from_value(params.clone())
        .map_err(|e| invalid(format!("invalid instance.destroy params: {e}")))?;
    let name = clone_name(params.instance_id);
    let started = Instant::now();
    remove_clone(host, &name).map_err(|e| failed("cleanup", e))?;
    let delete = done(started.elapsed());
    let started = Instant::now();
    origin.remove(params.instance_id);
    let mirror = done(started.elapsed());
    Ok(json!({
        "platform": "macos", "clone": name, "removed": true,
        "phases": {"delete": delete, "mirror": mirror},
    }))
}

impl TaskSweep<'_> {
    fn check(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() || Instant::now() >= self.deadline {
            return Err("task VM reconciliation cancelled or expired".into());
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<VmEntry>, String> {
        self.check()?;
        let output = self.host.run_until(&VmpalCommand::List, self.deadline)?;
        if !output.success {
            return Err("cannot list task VMs".into());
        }
        parse_list(&output.stdout)
    }

    fn finish(&self, ports: &super::Ports, instance: u64) -> Result<(), String> {
        self.routes.close(instance);
        self.links
            .try_close(instance)
            .map_err(|e| format!("cannot remove state link: {e}"))?;
        super::git::MirrorOrigin::new(self.state_dir)
            .remove_mirror(instance)
            .map_err(|e| format!("cannot remove task mirror: {e}"))?;
        ports
            .release(instance)
            .map_err(|e| format!("cannot release task reservation: {e}"))
    }

    fn remove(
        &self,
        ports: &super::Ports,
        instance: u64,
        id: uuid::Uuid,
        reservation: &super::Reservation,
    ) -> Result<(), String> {
        let name = clone_name(instance);
        let current = self.list()?;
        if stopped_identity(&current, &name) != Some(id)
            || ports.reservation(instance).as_ref() != Some(reservation)
        {
            return Err("task VM identity, power or reservation changed".into());
        }
        self.check()?;
        let deleted = self
            .host
            .run_until(&VmpalCommand::DeleteStopped { name }, self.deadline)?;
        if !deleted.success {
            return Err("VMPal refused to delete the stopped task VM".into());
        }
        if let Err(error) = ports.orphan_deleted(instance) {
            tracing::warn!(instance, %error, "cannot record the task VM deletion for retry");
        }
        self.finish(ports, instance)
    }
}

/// Keep discovery, the fresh Hub read and all removals under the same lifecycle guard.
/// Rechecks can disqualify an original candidate, never introduce one.
pub(super) fn reconcile_orphans(
    sweep: &TaskSweep<'_>,
    inventory: impl FnOnce() -> Result<HashSet<u64>, String>,
) -> Result<Vec<u64>, String> {
    let listed = sweep.list()?;
    let ports = super::Ports::new(sweep.state_dir);
    let pending = ports
        .deleted_orphans()
        .map_err(|e| format!("cannot read task teardown records: {e}"))?;
    // Only the reservation written after create verified the guest and its forward proves ownership.
    let mut reservations = HashMap::new();
    for vm in &listed {
        sweep.check()?;
        if let Some(instance) = orbit_clone_instance(&vm.name)
            && let Some(reservation) = ports.reservation(instance)
        {
            reservations.insert(instance, reservation);
        }
    }
    sweep.check()?;
    let inventory = inventory()?;
    sweep.check()?;
    let mut removed = Vec::new();
    let mut first_error = None;
    for instance in pending {
        sweep.check()?;
        let name = clone_name(instance);
        if !inventory.contains(&instance)
            && !listed.iter().any(|vm| vm.name.eq_ignore_ascii_case(&name))
            && ports
                .orphan_cleanup_pending(instance)
                .map_err(|e| format!("cannot confirm task teardown: {e}"))?
            && let Err(error) = sweep.finish(&ports, instance)
        {
            tracing::warn!(instance, %error, "could not finish task VM cleanup");
            first_error.get_or_insert(error);
        }
    }
    for (instance, id) in orphans(&listed, &inventory) {
        sweep.check()?;
        let Some(reservation) = reservations.get(&instance) else {
            tracing::warn!(instance, "keeping task VM without a trusted reservation");
            continue;
        };
        match sweep.remove(&ports, instance, id, reservation) {
            Ok(()) => removed.push(instance),
            Err(error) => {
                tracing::warn!(instance, %error, "could not reconcile orphaned task VM");
                first_error.get_or_insert(error);
            }
        }
    }
    first_error.map_or(Ok(removed), Err)
}

/// Deletes every converge work and verify clone VMPal holds: no converge outlives the agent process that ran it. A
/// clone that is not stopped is turned off first. Task clones, templates and user VMs are never touched.
///
/// Returns the clones removed. One clone that cannot be removed does not stop the rest; the first failure is returned
/// after the sweep.
///
/// # Errors
/// The list could not be read, or a clone could not be removed.
pub(crate) fn sweep_converge_orphans(host: &dyn Host) -> Result<Vec<String>, String> {
    let mut removed = Vec::new();
    let mut first_error = None;
    for vm in list(host)?
        .into_iter()
        .filter(|vm| is_converge_clone(&vm.name))
    {
        if !vm.is_stopped() {
            let stop = VmpalCommand::Stop {
                name: vm.name.clone(),
                force: true,
            };
            // `delete --force` turns a running VM off as well, so a failed stop only leaves that to the delete.
            if let Err(error) = checked(host, &stop) {
                tracing::warn!(vm = %vm.name, %error, "could not stop a leftover converge clone");
            }
        }
        match remove_clone(host, &vm.name) {
            Ok(()) => removed.push(vm.name),
            Err(e) => {
                first_error.get_or_insert(format!("{}: {e}", vm.name));
            }
        }
    }
    first_error.map_or(Ok(removed), Err)
}

/// The sealed templates of a Mac, as its node state reports them.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Templates {
    /// Stopped VMs that are not Orbit's ephemeral clones, sorted.
    pub(crate) names: Vec<String>,
    /// Running (or otherwise active, non-stopped) non-ephemeral VMs, sorted.
    pub(crate) running: Vec<String>,
    /// The digest of the approved provider CLI set a refresh verified in the disk each name has now.
    pub(crate) verified: BTreeMap<String, String>,
}

/// The sealed templates VMPal holds, with the evidence in `state`.
///
/// # Errors
/// The list could not be read.
pub(crate) fn vm_templates(host: &dyn Host, state: &Path) -> Result<Templates, String> {
    let listed = list(host)?;
    let names = templates(&listed);
    let running = running_templates(&listed);
    let verified = names
        .iter()
        .filter_map(|name| {
            let clis = verified::read(state, name, stopped_identity(&listed, name)?)?;
            Some((name.clone(), clis))
        })
        .collect();
    Ok(Templates {
        names,
        running,
        verified,
    })
}

/// The Instance IDs of the Orbit clones VMPal holds.
///
/// # Errors
/// The list could not be read.
pub(crate) fn clone_instances(host: &dyn Host) -> Result<Vec<u64>, String> {
    Ok(list(host)?
        .iter()
        .filter_map(|vm| orbit_clone_instance(&vm.name))
        .collect())
}

/// Only a running clone can own its shared-network address.
pub(crate) fn clone_address(host: &dyn Host, id: u64) -> Option<std::net::IpAddr> {
    match clone_ownership(host, id) {
        Ownership::Running(ip) => Some(ip),
        Ownership::Absent | Ownership::Unknown(_) => None,
    }
}

/// What one host status lookup proves about a clone's shared-network address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ownership {
    /// VMPal reports the clone running at this address.
    Running(std::net::IpAddr),
    /// VMPal answered: the clone is stopped or reports no address.
    Absent,
    /// The lookup itself failed (VMPal could not run, exited non-zero, timed out or answered unreadably). It proves
    /// nothing either way.
    Unknown(String),
}

/// Tells a stopped or address-less clone apart from a lookup that failed.
pub(crate) fn clone_ownership(host: &dyn Host, id: u64) -> Ownership {
    let output = match checked(
        host,
        &VmpalCommand::Status {
            name: clone_name(id),
        },
    ) {
        Ok(output) => output,
        Err(error) => return Ownership::Unknown(error),
    };
    let status = match parse_status(&output.stdout) {
        Ok(status) => status,
        Err(error) => return Ownership::Unknown(error),
    };
    match status.address.filter(|_| status.running) {
        None => Ownership::Absent,
        Some(address) => address.parse().map_or_else(
            |_| Ownership::Unknown(format!("unreadable address {address}")),
            Ownership::Running,
        ),
    }
}

/// A run that exited 0.
fn checked(host: &dyn Host, command: &VmpalCommand) -> Result<CmdOutput, String> {
    let output = host.run(command)?;
    if output.success {
        Ok(output)
    } else {
        Err(format!("vmpal exited non-zero: {}", describe(&output)))
    }
}

/// The VMs VMPal lists.
fn list(host: &dyn Host) -> Result<Vec<VmEntry>, String> {
    let output = checked(host, &VmpalCommand::List)?;
    parse_list(&output.stdout)
}

/// `delete --force --permanently`; when it fails, the VM counts as gone if the list no longer shows it.
fn remove_clone(host: &dyn Host, name: &str) -> Result<(), String> {
    let delete = VmpalCommand::Delete {
        name: name.to_owned(),
    };
    let reason = match host.run(&delete) {
        Ok(output) if output.success => return Ok(()),
        Ok(output) => describe(&output),
        Err(e) => e,
    };
    let listed = list(host)
        .map_err(|e| format!("cannot delete the VM ({reason}) or confirm it is gone ({e})"))?;
    if listed.iter().any(|vm| vm.name == name) {
        Err(format!("cannot delete the VM: {reason}"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::cell::RefCell;
    use std::collections::{BTreeSet, VecDeque};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Mutex, OnceLock};

    use super::super::git::MirrorOrigin;
    use super::*;

    type Queue = VecDeque<Result<CmdOutput, String>>;

    /// A scripted host: `vmpal` runs answer from per-subcommand queues, else from the set of VMs it holds.
    #[derive(Default)]
    pub(crate) struct FakeHost {
        pub(crate) runs: RefCell<Vec<VmpalCommand>>,
        pub(crate) during_start: Option<Receiver<Sender<()>>>,
        /// When set, exercise real host staging and the guest file installer in a temporary home.
        pub(crate) guest_home: Option<std::path::PathBuf>,
        /// When set, exercise the bundle scripts against a synthetic guest home.
        pub(crate) conn_home: Option<std::path::PathBuf>,
        pub(super) missing_release: bool,
        /// The VMs VMPal holds: templates and clones.
        pub(crate) vms: RefCell<BTreeSet<String>>,
        /// Answers by subcommand word; an empty queue falls back to the VM set.
        pub(crate) answers: RefCell<Vec<(&'static str, Queue)>>,
        pub(crate) delete_fails: RefCell<bool>,
        /// `delete` fails once a `clone` ran, so the clean-slate delete before it still works.
        pub(crate) delete_fails_after_clone: RefCell<bool>,
        /// What `copy_in` was asked to copy: clone, guest path and bytes.
        pub(crate) copies: RefCell<Vec<(String, String, Vec<u8>)>>,
        /// The first run whose arguments contain the text answers the result, once.
        pub(crate) fail_when: RefCell<Vec<(&'static str, Result<CmdOutput, String>)>>,
        /// What the guest's Conn Server names inside the clone: `env-1` when unset, no answer on `Err`.
        pub(crate) guest_environment: RefCell<Option<Result<String, String>>>,
    }

    /// The commit the fake origin's base branch names.
    pub(crate) const BASE_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    /// An origin whose base branch names [`BASE_COMMIT`], or nothing; it records the tokens it was given.
    #[derive(Default)]
    pub(crate) struct FakeOrigin {
        pub(crate) missing: bool,
        pub(crate) tokens: Mutex<Vec<Option<String>>>,
        pub(crate) during_start: Option<Sender<Sender<()>>>,
        pub(crate) bundle_path: OnceLock<std::path::PathBuf>,
        pub(crate) bundle_error: Option<&'static str>,
        /// The state folder whose mirror a fetch fills and a removal deletes, through the real [`MirrorOrigin`].
        pub(crate) state: Option<std::path::PathBuf>,
    }

    impl FakeOrigin {
        /// The mirror folder of `instance_id` under this origin's state folder.
        pub(crate) fn mirror_dir(state: &std::path::Path, instance_id: u64) -> std::path::PathBuf {
            state
                .join("instance-repositories")
                .join(format!("{instance_id}.git"))
        }
    }

    impl Origin for FakeOrigin {
        fn fetch(
            &self,
            instance_id: u64,
            _: &str,
            _: &str,
            token: Option<&str>,
        ) -> Result<Option<String>, String> {
            self.tokens.lock().unwrap().push(token.map(str::to_owned));
            if let Some(state) = &self.state {
                let mirror = Self::mirror_dir(state, instance_id);
                std::fs::create_dir_all(&mirror).map_err(|e| e.to_string())?;
                std::fs::write(mirror.join("HEAD"), "ref: refs/heads/main\n")
                    .map_err(|e| e.to_string())?;
            }
            Ok((!self.missing).then(|| BASE_COMMIT.to_owned()))
        }

        fn remove(&self, instance_id: u64) {
            if self.during_start.is_some() {
                let path = self
                    .bundle_path
                    .get()
                    .expect("prep finished before rollback");
                assert!(
                    !path.parent().unwrap().exists(),
                    "bundle survived until rollback"
                );
            }
            if let Some(state) = &self.state {
                MirrorOrigin::new(state).remove(instance_id);
            }
        }

        fn bundle(&self, _: u64, _: &str, _: &str, _: &std::path::Path) -> Result<(), String> {
            Ok(())
        }

        fn bundle_head(&self, _: u64, _: &str, file: &std::path::Path) -> Result<(), String> {
            // Rendezvous inside both calls. The timeouts only bound a deadlock on regression.
            if let Some(start) = &self.during_start {
                let (ack, started) = mpsc::channel();
                start.send(ack).unwrap();
                started.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            std::fs::write(file, b"bundle").map_err(|e| e.to_string())?;
            self.bundle_path.set(file.to_owned()).unwrap();
            if let Some(error) = self.bundle_error {
                return Err(error.into());
            }
            Ok(())
        }
    }

    pub(crate) fn model_files(id: u64, _: Option<&str>) -> Result<ModelFiles, String> {
        Ok(ModelFiles {
            env: Zeroizing::new(format!("ROUTER_TOKEN=placeholder-{id}\n")),
            codex_config: "model_provider = \"orbit\"\n".into(),
        })
    }

    pub(crate) fn environment(_: u16) -> Result<conn_guest::Environment, String> {
        Ok(conn_guest::Environment {
            id: "env-1".into(),
            version: None,
            label: None,
        })
    }

    /// Services that admit every clone, answer `env-1`, and fetch through `origin`.
    pub(crate) fn services(origin: &FakeOrigin) -> Services<'_> {
        Services {
            model: &model_files,
            environment: &environment,
            origin,
            owner: None,
            state: Path::new("/nonexistent"),
            vm_link: None,
        }
    }

    pub(crate) fn ok(stdout: &str) -> Result<CmdOutput, String> {
        Ok(CmdOutput {
            success: true,
            code: Some(0),
            signal: None,
            stdout: stdout.into(),
            stderr: String::new(),
        })
    }

    pub(crate) fn exit_error(stderr: &str) -> Result<CmdOutput, String> {
        Ok(CmdOutput {
            success: false,
            code: Some(1),
            signal: None,
            stdout: String::new(),
            stderr: stderr.into(),
        })
    }

    /// `info --json` of a clone that shares nothing with the host.
    const ISOLATED_INFO: &str =
        r#"{"settings":{"clipboard":false,"dragAndDrop":false,"sharedFolders":[]}}"#;

    /// `list --json` as the real CLI prints it.
    pub(crate) fn list_of(names: &[&str]) -> String {
        let vms: Vec<Value> = names
            .iter()
            .map(|name| {
                let id = orbit_clone_instance(name).map(|id| uuid::Uuid::from_u128(id.into()));
                json!({"name": name, "state": "stopped", "id": id})
            })
            .collect();
        json!({ "vms": vms }).to_string()
    }

    impl FakeHost {
        pub(crate) fn with_template(name: &str) -> Self {
            let host = Self::default();
            host.vms.borrow_mut().insert(name.to_owned());
            host
        }

        pub(crate) fn answer(&self, word: &'static str, result: Result<CmdOutput, String>) {
            let mut answers = self.answers.borrow_mut();
            if let Some((_, queue)) = answers.iter_mut().find(|(w, _)| *w == word) {
                queue.push_back(result);
            } else {
                answers.push((word, VecDeque::from([result])));
            }
        }

        pub(crate) fn words(&self) -> Vec<String> {
            self.runs
                .borrow()
                .iter()
                .map(|c| c.args()[0].clone())
                .collect()
        }

        pub(crate) fn has_vm(&self, name: &str) -> bool {
            self.vms.borrow().contains(name)
        }

        fn cloned(&self) -> bool {
            self.runs
                .borrow()
                .iter()
                .any(|c| matches!(c, VmpalCommand::Clone { .. }))
        }
    }

    impl Host for FakeHost {
        fn conn_sha256(&self) -> Result<String, String> {
            if self.missing_release {
                return Err("/private/host-secret".into());
            }
            use sha2::{Digest, Sha256};
            Ok(format!("{:x}", Sha256::digest(b"released")))
        }

        fn conn_archive(&self) -> Result<(tempfile::TempDir, std::path::PathBuf), String> {
            let home = self
                .conn_home
                .as_ref()
                .expect("matching hashes need no archive");
            if home.join("archive-failure").exists() {
                return Err("/private/host-secret".into());
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("release.zip");
            std::fs::write(&path, "released").unwrap();
            Ok((dir, path))
        }

        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            let cloned_before = self.cloned();
            self.runs.borrow_mut().push(command.clone());
            if matches!(command, VmpalCommand::Start { .. })
                && let Some(preparing) = &self.during_start
            {
                let ack = preparing.recv_timeout(Duration::from_secs(10)).unwrap();
                ack.send(()).unwrap();
            }
            if let VmpalCommand::Copy { from, to, .. } = command
                && !to.contains(":orbit-install-")
                && !to.contains(":orbit-conn-")
            {
                assert_eq!(std::fs::read(from).unwrap(), b"bundle");
            }
            let joined = command.args().join(" ");
            let planted = {
                let mut fail_when = self.fail_when.borrow_mut();
                fail_when
                    .iter()
                    .position(|(needle, _)| joined.contains(needle))
                    .map(|at| fail_when.remove(at).1)
            };
            if let Some(answer) = planted {
                return answer;
            }
            let word = command.args()[0].clone();
            let queued = self
                .answers
                .borrow_mut()
                .iter_mut()
                .find(|(w, _)| *w == word)
                .and_then(|(_, queue)| queue.pop_front());
            if let Some(answer) = queued {
                if let (Ok(output), VmpalCommand::Clone { clone, .. }) = (&answer, command)
                    && output.success
                {
                    self.vms.borrow_mut().insert(clone.clone());
                }
                return answer;
            }
            if let VmpalCommand::Copy { from, to, .. } = command
                && let Some((_, file)) = to.split_once(':')
                && file.starts_with("orbit-conn-")
            {
                std::fs::copy(from, self.conn_home.as_ref().unwrap().join(file)).unwrap();
                return ok("");
            }
            if let VmpalCommand::Exec { command, .. } = command
                && matches!(
                    command.get(2).map(String::as_str),
                    Some(conn_bundle::HASH | conn_bundle::INSTALL)
                )
            {
                return match &self.conn_home {
                    Some(home) => Ok(conn_bundle::fixture(home, command)),
                    None => ok(&self.conn_sha256()?),
                };
            }
            if let Some(home) = &self.guest_home
                && let VmpalCommand::Exec {
                    command, cwd: None, ..
                } = command
                && (command.get(2).is_some_and(|s| {
                    [INSTALL_FILES, FILES_CURRENT, STALE_FILES].contains(&s.as_str())
                }) || command[0] == "/bin/rm")
            {
                let mut command = command.clone();
                if command[0] == "/bin/sh" {
                    // Record GUI environment writes without touching the host's launchd session.
                    command[2] =
                        command[2].replace("/bin/launchctl setenv", "echo >> launchctl.env");
                }
                let out = std::process::Command::new(&command[0])
                    .args(&command[1..])
                    .current_dir(home)
                    .env("HOME", home)
                    .output()
                    .unwrap();
                assert!(out.stderr.is_empty());
                return Ok(CmdOutput {
                    success: out.status.success(),
                    code: out.status.code(),
                    stdout: String::from_utf8(out.stdout).unwrap(),
                    ..Default::default()
                });
            }
            match command {
                VmpalCommand::Clone { clone, .. } => {
                    self.vms.borrow_mut().insert(clone.clone());
                    ok("")
                }
                VmpalCommand::Delete { name } | VmpalCommand::DeleteStopped { name } => {
                    if *self.delete_fails.borrow()
                        || (cloned_before && *self.delete_fails_after_clone.borrow())
                    {
                        return exit_error("permission denied");
                    }
                    if self.vms.borrow_mut().remove(name) {
                        ok("")
                    } else {
                        exit_error(&format!("vmpal: VMPal has no VM “{name}”."))
                    }
                }
                VmpalCommand::List => {
                    let names: Vec<String> = self.vms.borrow().iter().cloned().collect();
                    let names: Vec<&str> = names.iter().map(String::as_str).collect();
                    ok(&list_of(&names))
                }
                VmpalCommand::Status { .. } => ok(r#"{"state":"running"}"#),
                VmpalCommand::Info { .. } => ok(ISOLATED_INFO),
                // The first checkout's script answers the commit it was asked to check out, its fourth argument.
                VmpalCommand::Exec { command, .. }
                    if command.get(2).map(String::as_str) == Some(CONN_READY_SCRIPT) =>
                {
                    match self
                        .guest_environment
                        .borrow()
                        .clone()
                        .unwrap_or_else(|| Ok("env-1".into()))
                    {
                        Ok(id) => ok(&json!({"environmentId": id}).to_string()),
                        Err(e) => exit_error(&e),
                    }
                }
                VmpalCommand::Exec { command, .. }
                    if command.len() == 11 && command[2].contains("checkout --quiet -B") =>
                {
                    ok(&format!("{}\n", command[7]))
                }
                VmpalCommand::Rename { .. } | VmpalCommand::Isolate { .. } => {
                    panic!("task entered template maintenance")
                }
                VmpalCommand::Configure { .. }
                | VmpalCommand::Unshare { .. }
                | VmpalCommand::Start { .. }
                | VmpalCommand::Stop { .. }
                | VmpalCommand::Exec { .. }
                | VmpalCommand::Copy { .. } => ok(""),
            }
        }

        fn copy_in(
            &self,
            name: &str,
            guest_path: &str,
            contents: &[u8],
        ) -> Result<CmdOutput, String> {
            self.copies.borrow_mut().push((
                name.to_owned(),
                guest_path.to_owned(),
                contents.to_vec(),
            ));
            let (dir, staged) = super::super::SystemHost::new(None).stage(contents).unwrap();
            if let Some(home) = &self.guest_home {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(dir.path().metadata().unwrap().mode() & 0o7777, 0o700);
                assert_eq!(staged.metadata().unwrap().mode() & 0o7777, 0o600);
                std::fs::copy(&staged, home.join(guest_path)).unwrap();
            }
            self.run(&VmpalCommand::Copy {
                from: staged.to_str().unwrap().into(),
                to: format!("{name}:{guest_path}"),
                timeout: DELIVERY_TIMEOUT,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::guest::GUEST_WORKSPACE;
    use super::fake::{BASE_COMMIT, FakeHost, FakeOrigin, exit_error, list_of, ok, services};
    use super::*;

    fn order(extra: Value) -> Value {
        let mut base = json!({
            "instance_id": 7,
            "vm_template": {"name": "mac-base"},
            "conn": {"listen": "10.44.0.5", "port": 41000, "label": "x.shop", "title": "Shop"},
        });
        base.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        base
    }

    fn task_order() -> Value {
        order(json!({
            "repository_url": "https://github.com/acme/shop.git",
            "source_token": "ghs_secrettoken123",
            "base_branch": "main",
            "branch": "orbit/task-7",
            "agent_home_files": [
                {"path": ".orbit/hooks/turn", "content": "#!/bin/sh\n", "executable": true},
                {"path": ".orbit/notes", "content": "n", "executable": false},
            ],
        }))
    }

    fn run(host: &FakeHost, params: &Value) -> Result<Value, ActionError> {
        create(host, &services(&FakeOrigin::default()), params)
    }

    /// The guest commands of a run, as their argument vectors after `--`.
    fn guest_commands(host: &FakeHost) -> Vec<Vec<String>> {
        host.runs
            .borrow()
            .iter()
            .filter_map(|c| match c {
                VmpalCommand::Exec { command, .. } => Some(command.clone()),
                _ => None,
            })
            .collect()
    }

    fn assert_skipped(host: &FakeHost, steps: &[&str]) {
        for step in steps {
            assert!(
                !host
                    .runs
                    .borrow()
                    .iter()
                    .any(|run| run.args().join(" ").contains(step)),
                "unexpected {step}"
            );
        }
    }

    #[test]
    fn conn_phase_sums_only_restart_and_readiness_before_rounding() {
        let restart = Duration::from_millis(140);
        let ready = Duration::from_millis(240);
        assert_eq!(conn_phase("vm", restart, ready)["seconds"], 0.4);
    }

    /// Where a phase's first guest command or copy falls in the run, by a text its arguments contain.
    fn position(host: &FakeHost, needle: &str) -> usize {
        host.runs
            .borrow()
            .iter()
            .position(|c| c.args().join(" ").contains(needle))
            .unwrap_or_else(|| panic!("no run contains {needle}"))
    }

    /// The lifecycle words of a create without a checkout, after `list` and before nothing else.
    const PLAIN_CREATE: [&str; 12] = [
        "list", "clone", "set", "info", "start", "status", // the VM
        "cp", "exec", // the model files
        "exec", "exec", // bundle hash and restart
        "exec", "exec", // readiness and running executable
    ];

    #[test]
    fn mac_provider_template_task_create_never_installs_or_selects_a_work_disk() {
        let host = FakeHost::with_template("nick-vm");
        let reserved = order(json!({"vm_template":{"name":"orbit-provider-work-x"}}));
        assert!(run(&host, &reserved).is_err());
        assert!(host.runs.borrow().is_empty());
        run(&host, &order(json!({"vm_template":{"name":"nick-vm"}}))).unwrap();
        assert_eq!(host.words(), PLAIN_CREATE);
        assert_skipped(
            &host,
            &[
                "--provider-template-guest",
                "orbit-provider-",
                "darwin-arm64",
            ],
        );
    }

    #[test]
    fn create_clones_pins_shared_nat_and_starts() {
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "status",
            ok(r#"{"state":"running","vm":{"internetAddress":"192.168.64.9"}}"#),
        );
        let out = run(&host, &order(json!({}))).unwrap();
        assert_eq!(out["container"], "orbit-task-7");
        assert!(out.get("clone").is_none());
        assert_eq!(out["address"], "192.168.64.9");
        assert_eq!(out["network"], "shared");
        assert_eq!(out["host_port"], 41000);
        assert_eq!(out["conn"], json!({"environment_id": "env-1"}));
        for phase in ["home", "checkout", "project"] {
            assert!(out["phases"].get(phase).is_none());
        }
        assert_eq!(out["branch"], Value::Null);
        assert_eq!(out["commit"], Value::Null);
        // One list finds the template and no earlier clone, so nothing is deleted first.
        assert_eq!(host.words(), PLAIN_CREATE);
        assert!(position(&host, "kickstart") < position(&host, "/usr/bin/curl"));
        assert_skipped(&host, &["checkout --quiet"]);
        assert!(host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
        let set = host.runs.borrow()[2].args();
        assert_eq!(
            set[set.len() - 8..],
            [
                "--forward",
                "41000:3773",
                "--clipboard",
                "off",
                "--drag-and-drop",
                "off",
                "--display",
                "1440x900@2x"
            ]
        );
    }

    #[test]
    fn a_task_create_runs_every_phase_in_order_and_answers_like_linux() {
        let host = FakeHost::with_template("mac-base");
        let origin = FakeOrigin::default();
        let out = create(&host, &services(&origin), &task_order()).unwrap();
        for phase in [
            "prepare",
            "clone",
            "network",
            "start",
            "home",
            "model",
            "conn_bundle",
            "conn",
            "checkout",
        ] {
            let entry = &out["phases"][phase];
            assert_eq!(entry["state"], "done");
            assert!(entry["seconds"].is_number());
        }
        assert_eq!(out["phases"]["conn_bundle"]["copied"], false);
        assert_skipped(
            &host,
            &[":orbit-conn-", "codesign", "/opt/conn-server/current"],
        );
        assert_eq!(out["platform"], "macos");
        assert_eq!(out["container"], "orbit-task-7");
        assert_eq!(out["branch"], "orbit/task-7");
        assert_eq!(out["commit"], BASE_COMMIT);
        assert_eq!(out["conn"]["environment_id"], "env-1");
        // Conn Server needs no project row: the Conn relay launches task threads on the workspace folder.
        assert!(out["phases"].get("project").is_none());
        assert_skipped(&host, &["project add"]);

        let order = [
            "start orbit-task-7",
            "orbit-task-7:orbit-install-",
            INSTALL_FILES,
            "/usr/bin/shasum",
            "launchctl kickstart -k",
            "/bin/mkdir -p /srv/workspace",
            "checkout --quiet -B",
            "/usr/bin/curl",
            "conn-server 3773",
        ];
        let at: Vec<usize> = order.iter().map(|needle| position(&host, needle)).collect();
        assert!(at.windows(2).all(|w| w[0] < w[1]), "{order:?} at {at:?}");
        assert_eq!(
            origin.tokens.lock().unwrap().as_slice(),
            [Some("ghs_secrettoken123".to_owned())]
        );
        // The token reaches the host fetch only: no vmpal argument, copy or answer holds it.
        for run in host.runs.borrow().iter() {
            assert!(
                !run.args().join(" ").contains("ghs_secrettoken123"),
                "{run:?}"
            );
        }
        for (_, _, bytes) in host.copies.borrow().iter() {
            assert!(!String::from_utf8_lossy(bytes).contains("ghs_secrettoken123"));
        }
        assert!(!out.to_string().contains("ghs_secrettoken123"));
        // The checkout script sets `origin` to the plain URL.
        let checkout = guest_commands(&host)
            .into_iter()
            .find(|c| c.len() == 11 && c[2].contains("checkout --quiet -B"))
            .unwrap();
        assert_eq!(
            checkout[5..],
            [
                "main",
                "orbit/task-7",
                BASE_COMMIT,
                "https://github.com/acme/shop.git",
                orbit_git::DEFAULT_USER_NAME,
                orbit_git::DEFAULT_USER_EMAIL,
            ]
        );
    }

    fn stale_clone() -> (tempfile::TempDir, FakeHost, std::path::PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let binary = home
            .path()
            .join(super::super::guest::GUEST_CONN_USER_BINARY);
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, "template").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.conn_home = Some(home.path().to_owned());
        (home, host, binary)
    }

    #[test]
    fn conn_bundle_verifies_and_swaps_one_archive_before_restart() {
        let (home, host, binary) = stale_clone();
        let out = run(&host, &task_order()).unwrap();
        let phase = &out["phases"]["conn_bundle"];
        assert_eq!(phase["copied"], true);
        assert!(phase["seconds"].is_number());
        assert_eq!(std::fs::read_to_string(binary).unwrap(), "released");
        assert_eq!(
            std::fs::read_dir(home.path().join("Applications"))
                .unwrap()
                .count(),
            1
        );
        let copy = position(&host, "orbit-task-7:orbit-conn-");
        let install = position(&host, "codesign --verify --deep --strict");
        let restart = position(&host, "kickstart");
        assert!(copy < install && install + 1 < restart);
        let runs = host.runs.borrow();
        let VmpalCommand::Copy { from, to, .. } = &runs[copy] else {
            panic!("missing archive")
        };
        assert!(!std::path::Path::new(from).exists());
        assert!(!home.path().join(to.split_once(':').unwrap().1).exists());
        assert_eq!(
            runs.iter()
                .filter(
                    |c| matches!(c, VmpalCommand::Copy { to, .. } if to.contains(":orbit-conn-"))
                )
                .count(),
            1
        );
        assert!(
            runs[install + 1]
                .args()
                .contains(&conn_bundle::HASH.to_owned())
        );
    }

    #[test]
    fn conn_bundle_failures_remove_only_the_clone_and_report_safe_errors() {
        for (failure, message) in [
            ("host", "cannot read the host Conn Server"),
            ("guest", "cannot read the guest Conn Server"),
            ("archive-failure", "cannot archive the host Conn Server"),
            ("copy", "cannot copy Conn Server"),
            (
                "verify-failure",
                "Conn Server signature verification failed",
            ),
            ("first-move", "cannot replace Conn Server"),
            ("second-move", "cannot replace Conn Server"),
            (
                "wrong-hash",
                "installed Conn Server does not match the host",
            ),
            (
                "other-process",
                "running Conn Server does not match the host",
            ),
            (
                "running-hash",
                "running Conn Server does not match the host",
            ),
        ] {
            let (home, mut host, binary) = stale_clone();
            match failure {
                "host" => host.missing_release = true,
                "guest" => std::fs::remove_dir_all(home.path().join("Applications")).unwrap(),
                "copy" => host
                    .fail_when
                    .borrow_mut()
                    .push((":orbit-conn-", exit_error("/private/copy-secret"))),
                "running-hash" => host
                    .fail_when
                    .borrow_mut()
                    .push(("conn-server 3773", ok(&"b".repeat(64)))),
                _ => std::fs::write(home.path().join(failure), "").unwrap(),
            }
            let error = run(&host, &order(json!({}))).unwrap_err();
            assert_eq!(error, failed("conn", message), "{failure}");
            assert!(host.has_vm("mac-base"));
            assert!(!host.has_vm("orbit-task-7"));
            if matches!(failure, "first-move" | "second-move" | "verify-failure") {
                assert_eq!(std::fs::read_to_string(binary).unwrap(), "template");
            }
            if matches!(failure, "other-process" | "running-hash") {
                assert!(position(&host, "/usr/bin/curl") < position(&host, "conn-server 3773"));
            } else {
                assert_skipped(&host, &["kickstart"]);
            }
        }
    }

    #[test]
    fn bundle_preparation_overlaps_start_and_the_guest_copies_that_bundle() {
        let (during_start, preparing) = std::sync::mpsc::channel();
        let mut host = FakeHost::with_template("mac-base");
        host.during_start = Some(preparing);
        let origin = FakeOrigin {
            during_start: Some(during_start),
            ..FakeOrigin::default()
        };
        let out = create(&host, &services(&origin), &task_order()).unwrap();
        assert_eq!(out["commit"], BASE_COMMIT);
        let file = origin.bundle_path.get().unwrap();
        assert!(host.runs.borrow().iter().any(|cmd| matches!(
            cmd, VmpalCommand::Copy { from, .. } if std::path::Path::new(from) == file
        )));
        assert!(!file.parent().unwrap().exists());
    }

    #[test]
    fn vm_limit_joins_preparation_and_removes_the_bundle_mirror_and_clone() {
        let state = tempfile::tempdir().unwrap();
        let (during_start, preparing) = std::sync::mpsc::channel();
        let mut host = FakeHost::with_template("mac-base");
        host.during_start = Some(preparing);
        host.answer("start", exit_error("VZErrorVirtualMachineLimitExceeded"));
        let origin = FakeOrigin {
            during_start: Some(during_start),
            state: Some(state.path().to_owned()),
            ..FakeOrigin::default()
        };
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(error.phase(), Some("start"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!FakeOrigin::mirror_dir(state.path(), 7).exists());
        assert!(!origin.bundle_path.get().unwrap().parent().unwrap().exists());
    }

    #[test]
    fn host_bundle_failure_rolls_back_without_guest_checkout() {
        let state = tempfile::tempdir().unwrap();
        let host = FakeHost::with_template("mac-base");
        let origin = FakeOrigin {
            state: Some(state.path().to_owned()),
            bundle_error: Some("git.bundle_failed: verification failed"),
            ..FakeOrigin::default()
        };
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(
            error,
            failed("checkout", "git.bundle_failed: verification failed")
        );
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!FakeOrigin::mirror_dir(state.path(), 7).exists());
        assert!(!origin.bundle_path.get().unwrap().parent().unwrap().exists());
        assert_skipped(&host, &["/usr/bin/curl"]);
        assert!(
            !guest_commands(&host)
                .iter()
                .flatten()
                .any(|arg| arg == GUEST_WORKSPACE)
        );
    }

    fn assert_clean(host: &FakeHost) {
        let home = host.guest_home.as_ref().unwrap();
        let runs = host.runs.borrow();
        let VmpalCommand::Copy { from, .. } = &runs[6] else {
            panic!("missing copy")
        };
        assert!(!std::path::Path::new(from).parent().unwrap().exists());
        assert!(!std::fs::read_dir(home).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_str()
                .unwrap()
                .starts_with("orbit-install")
        }));
        for run in runs.iter() {
            for secret in ["placeholder-7", "home-secret"] {
                assert!(!run.args().join(" ").contains(secret));
            }
        }
    }

    /// The Hub's key in an order: 32 bytes of 7, unpadded base64url.
    const HUB_KEY: &str = "BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc";

    fn remote_control_order() -> Value {
        order(json!({"remote_control": {"port": 41001, "hub_public_key": HUB_KEY}}))
    }

    #[test]
    fn remote_control_create_forwards_its_port_and_installs_the_key_and_identity() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir().unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.guest_home = Some(home.path().into());
        let out = run(&host, &remote_control_order()).unwrap();
        assert_eq!(out["host_port"], 41000);
        assert_eq!(out["remote_control"], json!({"port": 41001}));
        assert!(out["phases"]["home"]["state"] == "done");
        // One `set` pins both forwards.
        let set = host.runs.borrow()[2].args();
        assert_eq!(
            set[6..10],
            ["--forward", "41000:3773", "--forward", "41001:3780"]
        );
        // The same one copy and one install carry both files with the model files.
        assert_eq!(host.copies.borrow().len(), 1);
        assert_eq!(&host.words()[..PLAIN_CREATE.len()], PLAIN_CREATE);
        let mode = |path| home.path().join(path).metadata().unwrap().mode() & 0o7777;
        assert_eq!(mode(".orbit/remote-control"), 0o700);
        for (path, expected) in [
            (".orbit/remote-control/hub.pub", format!("{HUB_KEY}\n")),
            (
                ".orbit/remote-control/instance.json",
                "{\"instance_id\":7}\n".to_owned(),
            ),
        ] {
            assert_eq!(
                std::fs::read_to_string(home.path().join(path)).unwrap(),
                expected,
                "{path}"
            );
            assert_eq!(mode(path), 0o600, "{path}");
        }
    }

    #[test]
    fn remote_control_absent_keeps_one_forward_and_installs_nothing_of_it() {
        let host = FakeHost::with_template("mac-base");
        let out = run(&host, &order(json!({}))).unwrap();
        assert_eq!(out["remote_control"], Value::Null);
        let set = host.runs.borrow()[2].args();
        assert_eq!(set.iter().filter(|a| *a == "--forward").count(), 1);
        let copies = host.copies.borrow();
        assert!(
            !copies
                .iter()
                .any(|(_, _, bytes)| String::from_utf8_lossy(bytes).contains(HUB_KEY))
        );
    }

    #[test]
    fn remote_control_bad_port_or_key_is_refused_before_any_clone() {
        for remote_control in [
            json!({"port": 41000, "hub_public_key": HUB_KEY}),
            json!({"port": 80, "hub_public_key": HUB_KEY}),
            json!({"port": 41001, "hub_public_key": "AAAA"}),
            json!({"port": 41001, "hub_public_key": HUB_KEY, "extra": 1}),
        ] {
            let host = FakeHost::with_template("mac-base");
            let error = run(&host, &order(json!({"remote_control": remote_control}))).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{remote_control}");
            assert!(
                !host.words().iter().any(|w| w == "clone"),
                "{remote_control}"
            );
        }
    }

    #[test]
    fn one_copy_and_one_exec_install_private_home_and_model_files() {
        use std::os::unix::fs::MetadataExt;
        let home = tempfile::tempdir().unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.guest_home = Some(home.path().into());
        let content = "home-secret \x00 $(exit 1) ' 世界\n\n";
        let mut params = task_order();
        params["agent_home_files"][1]["content"] = json!(content);
        run(&host, &params).unwrap();
        let mut steps = PLAIN_CREATE.to_vec();
        // This order also prepares the workspace, copies the Git bundle and checks it out before readiness.
        steps.splice(10..10, ["exec", "cp", "exec"]);
        assert_eq!(host.words(), steps);
        assert_eq!(position(&host, "kickstart"), 9);
        assert_eq!(host.copies.borrow().len(), 1);
        assert_clean(&host);
        let mode = |path| home.path().join(path).metadata().unwrap().mode() & 0o7777;
        for dir in [
            ".orbit",
            ".orbit/hooks",
            ".config",
            ".config/orbit",
            ".codex",
        ] {
            assert_eq!(mode(dir), 0o700, "{dir}");
        }
        for (path, expected, permissions) in [
            (".orbit/hooks/turn", "#!/bin/sh\n", 0o700),
            (".orbit/notes", content, 0o600),
            (
                ".config/orbit/model.env",
                &format!(
                    "ROUTER_TOKEN=placeholder-7\n{QUIC_LINES}{}",
                    proxy_environment()
                ),
                0o600,
            ),
            (".codex/config.toml", "model_provider = \"orbit\"\n", 0o644),
        ] {
            assert_eq!(
                std::fs::read(home.path().join(path)).unwrap(),
                expected.as_bytes()
            );
            assert_eq!(mode(path), permissions, "{path}");
        }
        let commands = guest_commands(&host);
        let restart = commands
            .iter()
            .find(|c| c[2].contains("kickstart"))
            .unwrap();
        assert_eq!(restart[..2], ["/bin/sh", "-c"]);
        assert_eq!(restart[4], "dev.hardimpact.conn.server");
        assert!(position(&host, ".codex/config.toml") < position(&host, "kickstart"));
        let ready = commands.iter().find(|c| c[2].contains("curl")).unwrap();
        assert_eq!(
            ready[4..],
            ["http://127.0.0.1:3773/.well-known/conn/environment", "45"]
        );
    }

    #[test]
    fn symlinks_fail_in_their_own_phase_and_leave_no_payload() {
        for (link, phase) in [
            (".orbit", "home"),
            (".orbit/hooks", "home"),
            (".orbit/notes", "home"),
            (".config", "model"),
            (".config/orbit", "model"),
            (".config/orbit/model.env", "model"),
            (".zshenv", "model"),
            (".codex/config.toml", "model"),
        ] {
            let home = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let path = home.path().join(link);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let target = match link {
                ".orbit/notes" | ".config/orbit/model.env" | ".codex/config.toml" => {
                    outside.path().join("missing")
                }
                _ => outside.path().to_owned(),
            };
            std::os::unix::fs::symlink(target, &path).unwrap();
            let mut host = FakeHost::with_template("mac-base");
            host.guest_home = Some(home.path().into());
            let error = run(&host, &task_order()).unwrap_err();
            assert_eq!(error.phase(), Some(phase), "{link}");
            assert!(path.is_symlink());
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
            assert!(!host.has_vm("orbit-task-7"));
            assert_clean(&host);
        }
    }

    #[test]
    fn failed_copy_or_spawn_removes_even_a_partial_guest_payload() {
        for word in ["cp", "exec"] {
            let home = tempfile::tempdir().unwrap();
            let mut host = FakeHost::with_template("mac-base");
            host.guest_home = Some(home.path().into());
            host.answer(word, Err("placeholder-7".into()));
            let error = run(&host, &order(json!({}))).unwrap_err();
            assert_eq!(error.phase(), Some("model"));
            assert!(!error.message().contains("placeholder-7"));
            assert_clean(&host);
            assert!(!host.has_vm("orbit-task-7"));
        }
    }

    #[test]
    fn a_failed_guest_copy_names_how_it_ended_and_none_of_its_output() {
        // Text no redaction could recognize, as a value of the copied environment would be.
        const CANARIES: [&str; 2] = ["stdout canary 7f3a", "stderr canary 9c1e"];
        let output = |code, signal| {
            Ok(CmdOutput {
                success: false,
                code,
                signal,
                stdout: format!("ROUTER_TOKEN={}\n", CANARIES[0]),
                stderr: format!("vmpal: {}\n", CANARIES[1]),
            })
        };
        let error = |text: &str| Err(format!("{text}{}{}", CANARIES[0], CANARIES[1]));
        for (result, reason) in [
            (output(Some(1), None), "exit 1"),
            (output(Some(125), None), "exit 125"),
            (output(None, Some(9)), "signal 9"),
            (output(None, None), "no exit status"),
            (Err("timed out".into()), "timed out"),
            (Err("cancelled".into()), "cancelled"),
            (error("cannot start: "), "spawn failed"),
            (error("cannot wait: "), "wait failed"),
            (error("cannot stage the file to copy: "), "staging failed"),
            (error(""), "execution failed"),
        ] {
            let host = FakeHost::with_template("mac-base");
            host.answer("cp", result);
            let error = run(&host, &order(json!({}))).unwrap_err();
            let shown = format!("{error:?}");
            for canary in CANARIES {
                assert!(!shown.contains(canary), "{shown}");
            }
            let message = format!("cannot copy guest files: vmpal cp failed: {reason}");
            assert_eq!(error, failed("model", message));
            assert!(!host.has_vm("orbit-task-7"));
        }
    }

    #[test]
    fn no_files_need_no_transfer() {
        let host = FakeHost::default();
        let origin = FakeOrigin::default();
        let services = Services {
            model: &|_, _| {
                Ok(ModelFiles {
                    env: Zeroizing::default(),
                    codex_config: String::new(),
                })
            },
            ..services(&origin)
        };
        let params = serde_json::from_value(order(json!({}))).unwrap();
        let mut phases = json!({});
        install_guest_files(&host, &services, &params, None, &mut phases).unwrap();
        assert_eq!(phases, json!({}));
        assert!(host.runs.borrow().is_empty());
    }

    /// An order whose `conn` names the Instance's facts, as the Hub sends them to every node.
    fn facts_order(conn: Value) -> Value {
        let mut params = order(json!({}));
        let facts = json!({
            "project_id": 12, "instance_id": 7, "project_slug": "shop", "instance_name": "feature-x",
            "node_name": "studio", "url": "https://feature-x.shop.orbit",
        });
        let target = params["conn"].as_object_mut().unwrap();
        target.extend(facts.as_object().unwrap().clone());
        target.extend(conn.as_object().unwrap().clone());
        params
    }

    const SERVICES_LINE: &str = "ORBIT_SERVICES_URL=http://192.168.64.1:8319\n";

    /// Conn Server's QUIC listener, open to the host bridge alone.
    const QUIC_LINES: &str = "CONN_QUIC_HOST=0.0.0.0\nCONN_QUIC_ALLOW_PEER=192.168.64.1\n";

    /// The production model environment's tail: the placeholder and the Orbit-services door.
    fn model_with_services(id: u64, _: Option<&str>) -> Result<ModelFiles, String> {
        Ok(ModelFiles {
            env: Zeroizing::new(format!("ROUTER_TOKEN=placeholder-{id}\n{SERVICES_LINE}")),
            codex_config: "model_provider = \"orbit\"\n".into(),
        })
    }

    /// Runs `create` for `params` in a fake guest home, with the production model environment's shape.
    fn run_in_home(params: &Value) -> (tempfile::TempDir, FakeHost, Result<Value, ActionError>) {
        let home = tempfile::tempdir().unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.guest_home = Some(home.path().into());
        let origin = FakeOrigin::default();
        let services = Services {
            model: &model_with_services,
            ..services(&origin)
        };
        let out = create(&host, &services, params);
        (home, host, out)
    }

    fn read(home: &tempfile::TempDir, path: &str) -> String {
        std::fs::read_to_string(home.path().join(path)).unwrap()
    }

    #[test]
    fn mac_internet_door_guest_gets_proxy_variables_in_all_three_places() {
        let home = tempfile::tempdir().unwrap();
        let mut host = FakeHost::with_template("mac-base");
        host.guest_home = Some(home.path().into());
        std::fs::write(home.path().join(".zshenv"),
            "export FIRST=1\n# >>> Orbit proxy >>>\nexport HTTP_PROXY=stale\n# <<< Orbit proxy <<<\nexport LAST=2\n"
        ).unwrap();
        run(&host, &task_order()).unwrap();
        assert_eq!(host.copies.borrow().len(), 1);
        assert_eq!(
            guest_commands(&host)
                .iter()
                .filter(|cmd| cmd[2] == INSTALL_FILES)
                .count(),
            1
        );
        assert_clean(&host);
        let model = read(&home, GUEST_MODEL_ENV);
        let mut shell = String::from("export FIRST=1\nexport LAST=2\n# >>> Orbit proxy >>>\n");
        let mut gui = String::new();
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "http_proxy",
            "https_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            let value = if key.eq_ignore_ascii_case("NO_PROXY") {
                "localhost,127.0.0.1,::1,192.168.64.1,.orbit,.test,.prod"
            } else {
                "http://192.168.64.1:3128"
            };
            assert!(
                model.lines().any(|line| line == format!("{key}={value}")),
                "{key}"
            );
            shell.push_str(&format!("export {key}={value}\n"));
            gui.push_str(&format!("{key} {value}\n"));
        }
        shell.push_str("# <<< Orbit proxy <<<\n");
        assert_eq!(read(&home, ".zshenv"), shell);
        assert_eq!(read(&home, "launchctl.env"), gui);
        #[cfg(target_os = "macos")]
        {
            let zsh = std::process::Command::new("/bin/zsh")
                .env_clear()
                .env("HOME", home.path())
                .args(["-c", "/usr/bin/env"])
                .output()
                .unwrap();
            assert!(zsh.status.success());
            let exported = String::from_utf8(zsh.stdout).unwrap();
            for entry in proxy_environment().lines() {
                assert!(exported.lines().any(|line| line == entry), "{entry}");
            }
        }
    }

    #[test]
    fn guest_model_env_opens_conn_quic_to_the_bridge_and_keeps_the_other_entries() {
        let (home, _, out) = run_in_home(&facts_order(json!({})));
        out.unwrap();
        let env = read(&home, GUEST_MODEL_ENV);
        let count = |entry: &str| env.lines().filter(|line| *line == entry).count();
        for entry in [
            "CONN_QUIC_HOST=0.0.0.0",
            "CONN_QUIC_ALLOW_PEER=192.168.64.1",
            "ROUTER_TOKEN=placeholder-7",
            SERVICES_LINE.trim_end(),
            "HTTP_PROXY=http://192.168.64.1:3128",
        ] {
            assert_eq!(count(entry), 1, "{entry}");
        }
        assert!(env.contains("\nORBIT_INSTANCE_FILE=/"));
        // Conn Server alone reads them.
        assert!(!read(&home, ".zshenv").contains("CONN_QUIC"));
    }

    #[test]
    fn mac_internet_door_no_proxy_lists_bridge_and_private_tlds() {
        let env = proxy_environment();
        let bypass = "localhost,127.0.0.1,::1,192.168.64.1,.orbit,.test,.prod";
        for key in ["NO_PROXY", "no_proxy"] {
            assert!(env.lines().any(|line| line == format!("{key}={bypass}")));
        }
    }

    #[test]
    fn guest_orbit_facts_written_in_the_one_transfer() {
        use std::os::unix::fs::MetadataExt;
        let (home, host, out) = run_in_home(&facts_order(json!({})));
        out.unwrap();
        assert_eq!(&host.words()[..PLAIN_CREATE.len()], PLAIN_CREATE);
        assert_eq!(host.copies.borrow().len(), 1);
        let installs = guest_commands(&host)
            .into_iter()
            .filter(|c| c.get(2).is_some_and(|s| s == INSTALL_FILES))
            .count();
        assert_eq!(installs, 1);
        assert_clean(&host);
        let mode = |path: &str| home.path().join(path).metadata().unwrap().mode() & 0o7777;
        assert_eq!(mode(".config/orbit"), 0o700);
        assert_eq!(mode(".config/orbit/instance"), 0o644);
        assert_eq!(mode(".config/orbit/model.env"), 0o600);
        // The format Linux renders for `/etc/orbit/instance`, from the same `conn` fields.
        assert_eq!(
            read(&home, ".config/orbit/instance"),
            concat!(
                "# Managed by Orbit.\n",
                "ORBIT_PROJECT_ID=12\n",
                "ORBIT_INSTANCE_ID=7\n",
                "ORBIT_PROJECT=shop\n",
                "ORBIT_PROJECT_NAME=\"Shop\"\n",
                "ORBIT_INSTANCE=feature-x\n",
                "ORBIT_NODE=studio\n",
                "ORBIT_URL=https://feature-x.shop.orbit\n",
            )
        );
        let canonical = home.path().canonicalize().unwrap();
        assert_eq!(
            read(&home, ".config/orbit/model.env"),
            format!(
                "ROUTER_TOKEN=placeholder-7\n{SERVICES_LINE}{QUIC_LINES}{}ORBIT_INSTANCE_FILE={}/.config/orbit/instance\n",
                proxy_environment(),
                canonical.display()
            )
        );
        // Both land before Conn Server restarts on fresh state, so it starts with them.
        assert!(position(&host, ".config/orbit/instance") < position(&host, "kickstart"));
    }

    #[test]
    fn guest_orbit_facts_instance_file_path_is_the_absolute_guest_home() {
        let (home, host, out) = run_in_home(&facts_order(json!({})));
        out.unwrap();
        // The host passes only the home-relative path; the installer resolves the home it runs in (`pwd -P`).
        let install = guest_commands(&host)
            .into_iter()
            .find(|c| c.get(2).is_some_and(|s| s == INSTALL_FILES))
            .unwrap();
        assert_eq!(
            install[5..7],
            [".config/orbit/model.env", ".config/orbit/instance"]
        );
        let env = read(&home, ".config/orbit/model.env");
        let path = env
            .lines()
            .find_map(|line| line.strip_prefix("ORBIT_INSTANCE_FILE="))
            .unwrap();
        let path = std::path::Path::new(path);
        assert!(path.is_absolute());
        assert_eq!(
            path,
            home.path()
                .canonicalize()
                .unwrap()
                .join(".config/orbit/instance")
        );
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            read(&home, ".config/orbit/instance")
        );
    }

    #[test]
    fn guest_orbit_facts_old_order_without_project_writes_none() {
        for conn in [
            json!({"project_id": null}),
            json!({"project_id": null, "instance_id": null, "project_slug": null}),
        ] {
            let mut params = facts_order(conn.clone());
            if conn.as_object().unwrap().len() > 1 {
                // An older Hub sends no identity field at all.
                params = order(json!({}));
            }
            let (home, host, out) = run_in_home(&params);
            out.unwrap();
            assert!(
                !home.path().join(".config/orbit/instance").exists(),
                "{conn}"
            );
            let env = read(&home, ".config/orbit/model.env");
            assert_eq!(
                env,
                format!(
                    "ROUTER_TOKEN=placeholder-7\n{SERVICES_LINE}{QUIC_LINES}{}",
                    proxy_environment()
                ),
                "{conn}"
            );
            let install = guest_commands(&host)
                .into_iter()
                .find(|c| c.get(2).is_some_and(|s| s == INSTALL_FILES))
                .unwrap();
            assert_eq!(install[5..7], [GUEST_MODEL_ENV, ""], "{conn}");
        }
    }

    #[test]
    fn guest_orbit_facts_refused_value_is_left_out() {
        // A refused id writes no file, as Linux does.
        for conn in [json!({"project_id": 0}), json!({"instance_id": 0})] {
            let (home, _, out) = run_in_home(&facts_order(conn.clone()));
            out.unwrap();
            assert!(
                !home.path().join(".config/orbit/instance").exists(),
                "{conn}"
            );
            assert!(!read(&home, ".config/orbit/model.env").contains("ORBIT_INSTANCE_FILE"));
        }
        // A refused optional fact is left out; the rest stays.
        let (home, _, out) = run_in_home(&facts_order(json!({
            "project_slug": " shop", "instance_name": "feature\nORBIT_PROJECT_ID=99",
            "node_name": "\"studio", "url": "file:///etc/passwd", "title": "  ",
        })));
        out.unwrap();
        assert_eq!(
            read(&home, ".config/orbit/instance"),
            "# Managed by Orbit.\nORBIT_PROJECT_ID=12\nORBIT_INSTANCE_ID=7\n"
        );
        assert!(read(&home, ".config/orbit/model.env").contains("ORBIT_INSTANCE_FILE="));
    }

    #[test]
    fn guest_orbit_facts_install_failure_rolls_back_in_phase_model() {
        for link in [".config/orbit/instance", ".config/orbit"] {
            let home = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let path = home.path().join(link);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let target = if link.ends_with("instance") {
                outside.path().join("missing")
            } else {
                outside.path().to_owned()
            };
            std::os::unix::fs::symlink(target, &path).unwrap();
            let mut host = FakeHost::with_template("mac-base");
            host.guest_home = Some(home.path().into());
            let origin = FakeOrigin::default();
            let services = Services {
                model: &model_with_services,
                ..services(&origin)
            };
            let error = create(&host, &services, &facts_order(json!({}))).unwrap_err();
            assert_eq!(error.phase(), Some("model"), "{link}");
            assert!(path.is_symlink());
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
            assert!(!host.has_vm("orbit-task-7"), "{link}");
            assert_clean(&host);
        }
    }

    fn restart_trace(plists: &[&str], fail_once: bool) -> String {
        restart_trace_on(plists, fail_once, false)
    }

    fn restart_trace_on(plists: &[&str], fail_once: bool, keep: bool) -> String {
        use std::{fs, os::unix::fs::PermissionsExt};

        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let agents = root.join("Library/LaunchAgents");
        fs::create_dir_all(&agents).unwrap();
        for label in plists {
            fs::write(agents.join(format!("{label}.plist")), "").unwrap();
            fs::write(root.join(label), "").unwrap();
        }
        let state = root.join("conn state");
        fs::create_dir(&state).unwrap();
        fs::write(state.join("old"), "").unwrap();
        if fail_once {
            fs::write(root.join("fail-once"), "").unwrap();
        }
        // Keep each job visible for one poll after bootout. Check the old state at
        // removal and the new state at startup, even for calls with redirected output.
        fs::write(
            root.join("launchctl"),
            r#"set -eu
job=${2#gui/501/}
case "$1" in
    print)
        if [ -f "$job.pending" ]; then
            [ -f "$STATE/old" ] || echo "early reset" >>trace
            echo "unload $job" >>trace
            rm "$job" "$job.pending"
            exit 0
        fi
        [ -f "$job" ];;
    bootout)
        echo "$*" >>trace
        : >"$job.pending";;
    bootstrap)
        [ "$2" = gui/501 ] && [ -f "$3" ] || exit 2
        echo "bootstrap ${3##*/}" >>trace
        if [ -f fail-once ]; then rm fail-once; exit 5; fi;;
    kickstart) echo "$*" >>trace;;
    *) exit 2;;
esac
if [ "$1" = bootstrap ] || [ "$1" = kickstart ]; then
    [ -d "$STATE" ] && [ ! -e "$STATE/old" ] || echo "late reset" >>trace
fi"#,
        )
        .unwrap();
        let script = CONN_RESTART_SCRIPT
            .replace("/bin/launchctl", "/bin/sh ./launchctl")
            .replace("/usr/bin/id -u", "echo 501")
            .replace("/bin/sleep 0.05", "echo sleep >>trace");
        let mut shell = if plists.is_empty() {
            // macOS sh expands ~ without HOME. Linux dash leaves it literal.
            let mut bash = std::process::Command::new("/bin/bash");
            bash.arg("--posix").env_remove("HOME");
            bash
        } else {
            let mut sh = std::process::Command::new("/bin/sh");
            sh.env("HOME", root);
            sh
        };
        let output = shell
            .current_dir(root)
            .env("STATE", &state)
            .args(["-c", &script, "orbit-guest", "server"])
            .arg(&state)
            .args(keep.then_some("keep"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(state.join("old").exists(), keep);
        if !keep {
            let mode = fs::metadata(state).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        fs::read_to_string(root.join("trace")).unwrap()
    }

    #[test]
    fn restart_quiesces_and_restores_the_loaded_model_watcher() {
        assert_eq!(
            restart_trace(&["server", "server-reload"], false),
            "bootout gui/501/server-reload\nunload server-reload\nsleep\n\
             bootout gui/501/server\nunload server\nsleep\n\
             bootstrap server.plist\nkickstart gui/501/server\nbootstrap server-reload.plist\n"
        );
    }

    #[test]
    fn a_woken_clones_restart_keeps_the_server_state() {
        // The fixture writes "late reset" at each start that still finds the old state.
        let kept = restart_trace_on(&["server", "server-reload"], false, true);
        assert_eq!(kept.matches("late reset").count(), 3);
        assert_eq!(
            kept.replace("late reset\n", ""),
            restart_trace(&["server", "server-reload"], false)
        );
    }

    #[test]
    fn restart_without_watcher_starts_the_server_without_killing_it() {
        assert_eq!(
            restart_trace(&["server"], false),
            "bootout gui/501/server\nunload server\nsleep\n\
             bootstrap server.plist\nkickstart gui/501/server\n"
        );
    }

    #[test]
    fn restart_retries_bootstrap_during_teardown() {
        assert_eq!(
            restart_trace(&["server"], true),
            "bootout gui/501/server\nunload server\nsleep\n\
             bootstrap server.plist\nsleep\nbootstrap server.plist\nkickstart gui/501/server\n"
        );
    }

    #[test]
    fn wake_starts_the_conn_job() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("launchctl"), r#"echo "$*""#).unwrap();
        let script = CONN_WAKE_SCRIPT
            .replace("/bin/launchctl", "/bin/sh ./launchctl")
            .replace("/usr/bin/id -u", "echo 501");
        let output = std::process::Command::new("/bin/sh")
            .current_dir(home.path())
            .args(["-c", &script, "orbit-guest", "server"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "kickstart gui/501/server\n"
        );
    }

    #[test]
    fn restart_without_home_or_a_standard_plist_replaces_the_running_server() {
        assert_eq!(restart_trace(&[], false), "kickstart -k gui/501/server\n");
    }

    #[test]
    fn conn_server_restarts_on_a_fresh_private_state_folder_before_it_is_read() {
        let host = FakeHost::with_template("mac-base");
        run(&host, &task_order()).unwrap();
        let commands = guest_commands(&host);
        let restart = commands
            .iter()
            .find(|c| c[2].contains("kickstart"))
            .unwrap();
        // The script gets the job label and the state folder as arguments, never spliced into its text.
        assert_eq!(
            restart[4..],
            ["dev.hardimpact.conn.server", "/opt/conn-server/state"]
        );
        assert_eq!(restart[2], CONN_RESTART_SCRIPT);
        // The server restarts before readiness is awaited and before the environment id is read.
        assert!(position(&host, "kickstart") < position(&host, "/usr/bin/curl"));
    }

    #[test]
    fn a_failed_conn_restart_or_probe_removes_the_clone() {
        for needle in ["kickstart", "/usr/bin/curl"] {
            let host = FakeHost::with_template("mac-base");
            host.fail_when
                .borrow_mut()
                .push((needle, exit_error("guest refused")));
            let error = run(&host, &order(json!({}))).unwrap_err();
            assert_eq!(error.phase(), Some("conn"), "{needle}");
            assert!(error.message().contains("guest refused"), "{needle}");
            assert!(!error.message().contains("placeholder-7"), "{needle}");
            assert!(!host.has_vm("orbit-task-7"), "{needle}");
        }
    }

    #[test]
    fn refusing_model_admission_prevents_all_guest_writes() {
        let host = FakeHost::with_template("mac-base");
        let origin = FakeOrigin::default();
        let refuse = |_: u64, _: Option<&str>| -> Result<ModelFiles, String> {
            Err("the node key is unreadable".into())
        };
        let services = Services {
            model: &refuse,
            ..services(&origin)
        };
        let error = create(&host, &services, &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("model"));
        assert_eq!(
            host.words(),
            ["list", "clone", "set", "info", "start", "status", "delete"]
        );
        assert!(host.copies.borrow().is_empty());
        assert!(!host.has_vm("orbit-task-7"));
    }

    #[test]
    fn restart_failure_beats_git_failure_and_joins_before_rollback() {
        let state = tempfile::tempdir().unwrap();
        let (during_start, preparing) = std::sync::mpsc::channel();
        let mut host = FakeHost::with_template("mac-base");
        host.during_start = Some(preparing);
        host.fail_when
            .borrow_mut()
            .push(("kickstart", exit_error("restart failed")));
        let origin = FakeOrigin {
            during_start: Some(during_start),
            state: Some(state.path().to_owned()),
            bundle_error: Some("secondary Git failure"),
            ..FakeOrigin::default()
        };
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("conn"));
        assert!(error.message().contains("restart failed"));
        assert_skipped(&host, &["/bin/mkdir -p /srv/workspace", "/usr/bin/curl"]);
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!FakeOrigin::mirror_dir(state.path(), 7).exists());
    }

    #[test]
    fn an_unreachable_host_forward_rolls_back_after_checkout() {
        let host = FakeHost::with_template("mac-base");
        let state = tempfile::tempdir().unwrap();
        let origin = FakeOrigin {
            state: Some(state.path().to_owned()),
            ..FakeOrigin::default()
        };
        let unready = |_: u16| -> Result<conn_guest::Environment, String> {
            Err("conn.unready: connect 127.0.0.1:41000: refused".into())
        };
        let services = Services {
            environment: &unready,
            ..services(&origin)
        };
        let error = create(&host, &services, &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("conn"));
        assert!(error.message().contains("conn.unready"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!origin.bundle_path.get().unwrap().parent().unwrap().exists());
        assert!(position(&host, "checkout --quiet") < position(&host, "/usr/bin/curl"));
        assert!(!FakeOrigin::mirror_dir(state.path(), 7).exists());
    }

    #[test]
    fn a_failed_checkout_removes_the_clone() {
        let host = FakeHost::with_template("mac-base");
        let origin = FakeOrigin {
            missing: true,
            ..FakeOrigin::default()
        };
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("checkout"));
        assert!(error.message().contains("no branch main"));
        assert!(!host.has_vm("orbit-task-7"));

        let host = FakeHost::with_template("mac-base");
        host.fail_when
            .borrow_mut()
            .push(("checkout --quiet -B", exit_error("bundle verify failed")));
        let state = tempfile::tempdir().unwrap();
        let origin = FakeOrigin {
            state: Some(state.path().to_owned()),
            ..FakeOrigin::default()
        };
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("checkout"));
        assert_skipped(&host, &["/usr/bin/curl"]);
        assert!(!FakeOrigin::mirror_dir(state.path(), 7).exists());
        assert!(!origin.bundle_path.get().unwrap().parent().unwrap().exists());
        assert!(!host.has_vm("orbit-task-7"));
    }

    #[test]
    fn a_failed_create_deletes_the_host_mirror() {
        let state = tempfile::tempdir().unwrap();
        let mirror = FakeOrigin::mirror_dir(state.path(), 7);
        let origin = FakeOrigin {
            state: Some(state.path().to_path_buf()),
            ..FakeOrigin::default()
        };
        // The checkout fetched into the mirror; the readiness probe after it fails.
        let host = FakeHost::with_template("mac-base");
        host.fail_when
            .borrow_mut()
            .push(("/usr/bin/curl", exit_error("guest refused")));
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert_eq!(error.phase(), Some("conn"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!mirror.exists(), "the failed create left its mirror");
    }

    #[test]
    fn a_successful_create_keeps_the_mirror_and_destroy_deletes_it() {
        let state = tempfile::tempdir().unwrap();
        let mirror = FakeOrigin::mirror_dir(state.path(), 7);
        let origin = FakeOrigin {
            state: Some(state.path().to_path_buf()),
            ..FakeOrigin::default()
        };
        let host = FakeHost::with_template("mac-base");
        create(&host, &services(&origin), &task_order()).unwrap();
        assert!(mirror.exists(), "the merge-base fetch reuses the mirror");

        destroy(&host, &origin, &json!({"instance_id": 7})).unwrap();
        assert!(!host.has_vm("orbit-task-7"));
        assert!(!mirror.exists(), "destroy left the mirror");
        // A mirror that is already gone is progress.
        destroy(&host, &origin, &json!({"instance_id": 7})).unwrap();
    }

    #[test]
    fn a_destroy_that_leaves_the_vm_keeps_the_mirror() {
        let state = tempfile::tempdir().unwrap();
        let mirror = FakeOrigin::mirror_dir(state.path(), 7);
        std::fs::create_dir_all(&mirror).unwrap();
        let origin = FakeOrigin {
            state: Some(state.path().to_path_buf()),
            ..FakeOrigin::default()
        };
        let host = FakeHost::default();
        host.vms.borrow_mut().insert("orbit-task-7".into());
        *host.delete_fails.borrow_mut() = true;
        destroy(&host, &origin, &json!({"instance_id": 7})).unwrap_err();
        assert!(mirror.exists());
    }

    #[test]
    fn agent_home_files_accepts_missing_null_and_empty() {
        let params = |files: Option<Value>| -> CreateParams {
            let mut order = order(json!({}));
            if let Some(files) = files {
                order["agent_home_files"] = files;
            }
            serde_json::from_value(order).unwrap()
        };
        assert!(params(None).agent_home_files.is_empty());
        assert!(params(Some(Value::Null)).agent_home_files.is_empty());
        assert!(params(Some(json!([]))).agent_home_files.is_empty());
        let one = json!([{"path": ".orbit/notes", "content": "n", "executable": false}]);
        assert_eq!(params(Some(one)).agent_home_files.len(), 1);

        // End to end: a null list creates without installing any home file.
        let host = FakeHost::with_template("mac-base");
        run(&host, &order(json!({"agent_home_files": null}))).unwrap();
        assert_eq!(host.words(), PLAIN_CREATE);
    }

    #[test]
    fn the_task_branch_defaults_to_the_base_branch() {
        let host = FakeHost::with_template("mac-base");
        let mut params = task_order();
        params.as_object_mut().unwrap().remove("branch");
        let out = run(&host, &params).unwrap();
        assert_eq!(out["branch"], "main");
    }

    #[test]
    fn the_source_token_never_shows_in_debug_output_or_errors() {
        let params: CreateParams = serde_json::from_value(task_order()).unwrap();
        let debug = format!("{params:?}");
        assert!(!debug.contains("ghs_secrettoken123"), "{debug}");
        assert!(debug.contains("<redacted>"));

        let host = FakeHost::with_template("mac-base");
        let mut bad = task_order();
        bad["instance_id"] = json!("ghs_secrettoken123");
        let error = run(&host, &bad).unwrap_err();
        assert_eq!(error.code(), "validation.failed");
        assert!(!error.message().contains("ghs_secrettoken123"));
    }

    #[test]
    fn an_earlier_clone_of_the_instance_is_deleted_first() {
        let host = FakeHost::with_template("mac-base");
        host.vms.borrow_mut().insert("orbit-task-7".into());
        run(&host, &order(json!({}))).unwrap();
        assert_eq!(host.words()[..4], ["list", "delete", "clone", "set"]);
        assert!(host.has_vm("orbit-task-7"));
    }

    #[test]
    fn the_template_name_comes_from_the_order() {
        let host = FakeHost::with_template("nick-vm");
        let params = order(json!({"vm_template": {"name": "nick-vm"}}));
        run(&host, &params).unwrap();
        let clone = host
            .runs
            .borrow()
            .iter()
            .find_map(|c| match c {
                VmpalCommand::Clone { template, .. } => Some(template.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(clone, "nick-vm");
    }

    fn receipt_files(helper: &str) -> [AgentHomeFile; 2] {
        [
            (".orbit/receipt/SKILL.md", "skill", false),
            (".orbit/orbit-receipt", helper, true),
        ]
        .map(|(path, content, executable)| AgentHomeFile {
            path: path.into(),
            content: content.into(),
            executable,
        })
    }

    fn sync(host: &FakeHost, files: &[AgentHomeFile]) -> Result<(), String> {
        sync_home_files(host, 7, files, Instant::now() + Duration::from_secs(45))
    }

    fn home_host() -> (tempfile::TempDir, FakeHost) {
        let home = tempfile::tempdir().unwrap();
        let host = FakeHost {
            guest_home: Some(home.path().into()),
            ..FakeHost::default()
        };
        (home, host)
    }

    #[test]
    fn a_turn_sync_replaces_only_stale_files_and_leaves_conn_server_running() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let (home, host) = home_host();
        let meta = |path: &str| home.path().join(path).metadata().unwrap();
        let mode = |path: &str| meta(path).mode() & 0o7777;
        let chmod = |path: &str, mode| {
            std::fs::set_permissions(
                home.path().join(path),
                std::fs::Permissions::from_mode(mode),
            )
            .unwrap();
        };
        let copied = || {
            let copies = std::mem::take(&mut *host.copies.borrow_mut());
            copies
                .into_iter()
                .map(|(_, _, bytes)| String::from_utf8(bytes).unwrap())
                .collect::<Vec<_>>()
        };

        sync(&host, &receipt_files("old")).unwrap();
        assert_eq!(copied(), ["skillold"]);
        for (path, wanted) in [
            (".orbit", 0o700),
            (".orbit/receipt", 0o700),
            (".orbit/receipt/SKILL.md", 0o600),
            (".orbit/orbit-receipt", 0o700),
        ] {
            assert_eq!(mode(path), wanted, "{path}");
        }

        // Current files cost the one read-only check.
        let before = (
            meta(".orbit/receipt/SKILL.md").ino(),
            host.runs.borrow().len(),
        );
        sync(&host, &receipt_files("old")).unwrap();
        assert!(copied().is_empty());
        assert_eq!(host.runs.borrow().len(), before.1 + 1);

        // Only the changed helper is sent and replaced, as a new file.
        let old = std::fs::File::open(home.path().join(".orbit/orbit-receipt")).unwrap();
        sync(&host, &receipt_files("finding_outcomes")).unwrap();
        assert_eq!(copied(), ["finding_outcomes"]);
        assert_eq!(read(&home, ".orbit/orbit-receipt"), "finding_outcomes");
        assert_eq!(std::io::read_to_string(old).unwrap(), "old");
        assert_eq!(meta(".orbit/receipt/SKILL.md").ino(), before.0);

        // A changed mode of a file or a folder counts as stale.
        chmod(".orbit/orbit-receipt", 0o600);
        sync(&host, &receipt_files("finding_outcomes")).unwrap();
        assert_eq!(copied(), ["finding_outcomes"]);
        assert_eq!(mode(".orbit/orbit-receipt"), 0o700);
        chmod(".orbit/receipt", 0o755);
        sync(&host, &receipt_files("finding_outcomes")).unwrap();
        assert_eq!(copied(), ["skill"]);
        assert_eq!(mode(".orbit/receipt"), 0o700);

        let names: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [".orbit"], "no payload stays behind");
        for command in guest_commands(&host) {
            assert!(command[2] == STALE_FILES || command[2] == INSTALL_FILES);
            assert!(
                !command[3..]
                    .iter()
                    .any(|arg| arg.contains("finding_outcomes"))
            );
        }
    }

    #[test]
    fn a_turn_sync_refuses_bad_paths_and_links_before_it_writes() {
        let (home, host) = home_host();
        for bad in [
            ".ssh/authorized_keys",
            ".orbit/../x",
            "/etc/x",
            ".orbit/$(id)",
        ] {
            let mut files = receipt_files("new");
            files[1].path = bad.into();
            let error = sync(&host, &files).unwrap_err();
            assert_eq!(error, "agent home paths must be relative to ~/.orbit");
        }
        assert!(host.runs.borrow().is_empty());

        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("orbit-receipt");
        std::fs::write(&target, "kept").unwrap();
        let link = |to: &Path, at: &str| {
            std::os::unix::fs::symlink(to, home.path().join(at)).unwrap();
        };
        let refused = || {
            assert_eq!(
                sync(&host, &receipt_files("new")).unwrap_err(),
                "a link or special file is in the place of a file under ~/.orbit"
            );
            assert!(host.copies.borrow().is_empty());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept");
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 1);
        };
        link(outside.path(), ".orbit");
        refused();
        std::fs::remove_file(home.path().join(".orbit")).unwrap();
        std::fs::create_dir(home.path().join(".orbit")).unwrap();
        link(&target, ".orbit/orbit-receipt");
        refused();
    }

    #[test]
    fn a_failed_turn_sync_shows_no_content_and_removes_its_payload() {
        let secret = "synthetic-canary";
        for (step, error) in [
            (
                "find \"$1\"",
                "cannot check the files under ~/.orbit in the guest",
            ),
            (
                ":orbit-install-",
                "cannot copy the files for ~/.orbit to the guest",
            ),
            (
                "mktemp ./orbit-install",
                "cannot install the files under ~/.orbit in the guest",
            ),
        ] {
            let (home, host) = home_host();
            host.fail_when.borrow_mut().push((step, exit_error(secret)));
            assert_eq!(sync(&host, &receipt_files(secret)).unwrap_err(), error);
            assert_eq!(std::fs::read_dir(home.path()).unwrap().count(), 0, "{step}");
        }
        let (_home, host) = home_host();
        assert!(sync_home_files(&host, 7, &receipt_files(secret), Instant::now()).is_err());
        assert!(
            host.runs.borrow().is_empty(),
            "nothing runs past the deadline"
        );
    }

    #[test]
    fn create_refuses_bad_orders_before_running_anything() {
        let host = FakeHost::with_template("mac-base");
        let home = |path: &str| json!({"agent_home_files": [{"path": path, "content": "", "executable": false}]});
        let cases = [
            order(json!({"source": {"instance_id": 1, "snapshot": "s"}})),
            json!({"instance_id": 7, "conn": {"port": 41000, "title": "Shop"}}),
            order(json!({"vm_template": {"name": "../etc"}})),
            order(json!({"vm_template": {"name": ".."}})),
            order(json!({"conn": {"port": 0, "title": "Shop"}})),
            order(json!({"conn": {"port": 1023, "title": "Shop"}})),
            order(json!({"conn": {"listen": "10.44.0.5"}})),
            order(json!({"conn": {"port": 41000}})),
            order(json!({"conn": {"port": 41000, "title": "--all"}})),
            order(home("../.ssh/authorized_keys")),
            order(home(".orbit/../../etc/x")),
            order(home(".orbit/./x")),
            order(home(".orbit//x")),
            order(home(".orbit/$(id)")),
            order(home(&format!(".orbit/{}", "a".repeat(194)))),
            order(home("/Users/agent/.orbit/x")),
            order(json!({"repository_url": "https://github.com/acme/shop.git"})),
            json!({"instance_id": 7, "vm_template": {"name": "mac-base"}, "host_port": 41000}),
            json!({}),
        ];
        for case in cases {
            let error = run(&host, &case).unwrap_err();
            assert_eq!(error.code(), "validation.failed", "{case}");
        }
        assert!(host.runs.borrow().is_empty());
    }

    #[test]
    fn a_missing_template_is_refused_after_one_list() {
        let host = FakeHost::with_template("mac-base");
        let origin = FakeOrigin::default();
        let mut params = task_order();
        params["vm_template"]["name"] = json!("absent");
        let error = create(&host, &services(&origin), &params).unwrap_err();
        assert!(origin.tokens.lock().unwrap().is_empty());
        assert_eq!(error.code(), "validation.failed");
        assert_eq!(host.words(), ["list"]);
    }

    #[test]
    fn a_template_that_is_not_stopped_is_never_cloned() {
        for state in ["running", "starting", "stopping"] {
            let host = FakeHost::with_template("mac-base");
            host.answer(
                "list",
                ok(&json!({"vms": [{"name": "mac-base", "state": state}]}).to_string()),
            );
            let error = run(&host, &order(json!({}))).unwrap_err();
            assert_eq!(error.phase(), Some("clone"), "{state}");
            assert!(error.message().contains("not stopped"), "{state}");
            assert!(error.message().contains(state), "{state}");
            assert_eq!(host.words(), ["list"], "{state}");
        }
        // The state is read without regard to case.
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "list",
            ok(r#"{"vms":[{"name":"mac-base","state":"Stopped"}]}"#),
        );
        run(&host, &order(json!({}))).unwrap();
    }

    #[test]
    fn shared_folders_are_removed_before_the_clone_boots() {
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "info",
            ok(r#"{"settings":{"clipboard":false,"dragAndDrop":false,
                "sharedFolders":["/Users/nick/Code",{"path":"/Volumes/Data","name":"data"}]}}"#),
        );
        run(&host, &order(json!({}))).unwrap();
        assert_eq!(
            host.words()[..7],
            ["list", "clone", "set", "info", "set", "set", "info"]
        );
        let unshared: Vec<Vec<String>> = host.runs.borrow()[4..6]
            .iter()
            .map(VmpalCommand::args)
            .collect();
        assert_eq!(
            unshared,
            [
                ["set", "orbit-task-7", "--unshare", "/Users/nick/Code"],
                ["set", "orbit-task-7", "--unshare", "/Volumes/Data"],
            ]
        );
        assert!(position(&host, "--unshare") < position(&host, "start"));
    }

    #[test]
    fn a_clone_that_still_shares_with_the_host_is_removed_before_it_boots() {
        let cases = [
            r#"{"settings":{"clipboard":false,"dragAndDrop":false,"sharedFolders":["/Users/nick"]}}"#,
            r#"{"settings":{"clipboard":true,"dragAndDrop":false,"sharedFolders":[]}}"#,
            r#"{"settings":{"clipboard":false,"dragAndDrop":true,"sharedFolders":[]}}"#,
            r#"{"settings":{"clipboard":false,"dragAndDrop":false}}"#,
        ];
        for info in cases {
            let host = FakeHost::with_template("mac-base");
            host.answer("info", ok(info));
            host.answer("info", ok(info));
            let error = run(&host, &order(json!({}))).unwrap_err();
            assert_eq!(error.phase(), Some("network"), "{info}");
            assert!(!host.words().contains(&"start".to_owned()), "{info}");
            assert!(!host.has_vm("orbit-task-7"), "{info}");
            assert!(host.has_vm("mac-base"), "{info}");
        }
    }

    #[test]
    fn a_failed_clone_leaves_no_vm() {
        let host = FakeHost::with_template("mac-base");
        host.answer("clone", exit_error("copy failed"));
        let origin = FakeOrigin::default();
        let error = create(&host, &services(&origin), &task_order()).unwrap_err();
        assert!(origin.tokens.lock().unwrap().is_empty());
        assert_eq!(error.phase(), Some("clone"));
        assert!(error.message().contains("copy failed"));
        assert!(!host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
        assert_eq!(host.words(), ["list", "clone", "delete", "list"]);
    }

    #[test]
    fn a_failed_network_or_start_removes_the_partial_clone() {
        for word in ["set", "info", "start", "status"] {
            let host = FakeHost::with_template("mac-base");
            host.answer(word, exit_error("boom"));
            let origin = FakeOrigin::default();
            let error = create(&host, &services(&origin), &task_order()).unwrap_err();
            assert_eq!(
                origin.tokens.lock().unwrap().is_empty(),
                matches!(word, "set" | "info")
            );
            assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED, "{word}");
            assert!(!host.has_vm("orbit-task-7"), "{word}");
            assert!(host.has_vm("mac-base"));
            assert!(host.copies.borrow().is_empty(), "{word}");
        }
    }

    #[test]
    fn a_vm_that_is_not_running_after_start_is_removed() {
        let host = FakeHost::with_template("mac-base");
        host.answer("status", ok(r#"{"state":"stopped"}"#));
        let error = run(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.phase(), Some("start"));
        assert!(!host.has_vm("orbit-task-7"));
    }

    #[test]
    fn the_vm_limit_is_a_typed_error_and_removes_the_clone() {
        let host = FakeHost::with_template("mac-base");
        host.answer(
            "start",
            exit_error("VZErrorDomain: VZErrorVirtualMachineLimitExceeded"),
        );
        let error = run(&host, &order(json!({}))).unwrap_err();
        assert_eq!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert!(!host.has_vm("orbit-task-7"));
        assert!(host.has_vm("mac-base"));
    }

    #[test]
    fn a_vm_limit_whose_clone_cannot_be_removed_is_not_reported_as_retryable() {
        let host = FakeHost::with_template("mac-base");
        host.answer("start", exit_error("Maximum number of virtual machines"));
        *host.delete_fails_after_clone.borrow_mut() = true;
        let error = run(&host, &order(json!({}))).unwrap_err();
        assert_ne!(error.code(), INSTANCE_VM_LIMIT_REACHED);
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(error.message().contains("still there"));
    }

    #[test]
    fn destroy_deletes_and_is_repeatable() {
        let host = FakeHost::default();
        host.vms.borrow_mut().insert("orbit-task-7".into());
        let out = destroy(
            &host,
            &FakeOrigin::default(),
            &json!({"instance_id": 7, "nested": false}),
        )
        .unwrap();
        assert_eq!(out["removed"], true);
        assert!(!host.has_vm("orbit-task-7"));
        // Again, with the VM gone: the delete fails, the list shows it absent, and that is progress.
        destroy(&host, &FakeOrigin::default(), &json!({"instance_id": 7})).unwrap();
        assert_eq!(host.words(), ["delete", "delete", "list"]);
    }

    #[test]
    fn destroy_fails_while_the_vm_remains_or_the_list_is_unreadable() {
        let host = FakeHost::default();
        host.vms.borrow_mut().insert("orbit-task-7".into());
        *host.delete_fails.borrow_mut() = true;
        let error = destroy(&host, &FakeOrigin::default(), &json!({"instance_id": 7})).unwrap_err();
        assert_eq!(error.phase(), Some("cleanup"));
        assert!(error.message().contains("cannot delete the VM"));
        assert!(host.has_vm("orbit-task-7"));

        let host = FakeHost::default();
        host.answer("delete", exit_error("busy"));
        host.answer("list", ok("garbage"));
        let error = destroy(&host, &FakeOrigin::default(), &json!({"instance_id": 7})).unwrap_err();
        assert!(error.message().contains("confirm it is gone"));
        assert!(destroy(&host, &FakeOrigin::default(), &json!({})).is_err());
    }

    #[test]
    fn the_sweep_removes_only_converge_clones_and_stops_running_ones_first() {
        let host = FakeHost::default();
        let listed = [
            ("nick-vm", "running"),
            ("orbit-macos-abc", "stopped"),
            ("orbit-task-3", "running"),
            ("orbit-task-4", "stopped"),
            ("orbit-converge-work-abc", "running"),
            ("orbit-converge-verify-abc", "stopped"),
        ];
        let vms: Vec<Value> = listed
            .iter()
            .map(|(name, state)| json!({"name": name, "state": state}))
            .collect();
        host.answer("list", ok(&json!({ "vms": vms }).to_string()));
        for (name, _) in listed {
            host.vms.borrow_mut().insert(name.into());
        }
        let removed = sweep_converge_orphans(&host).unwrap();
        assert_eq!(
            removed,
            ["orbit-converge-work-abc", "orbit-converge-verify-abc"]
        );
        let mutations: Vec<Vec<String>> = host
            .runs
            .borrow()
            .iter()
            .filter(|c| !matches!(c, VmpalCommand::List))
            .map(VmpalCommand::args)
            .collect();
        assert_eq!(
            mutations,
            [
                vec!["stop", "orbit-converge-work-abc", "--force"],
                vec![
                    "delete",
                    "orbit-converge-work-abc",
                    "--force",
                    "--permanently"
                ],
                vec![
                    "delete",
                    "orbit-converge-verify-abc",
                    "--force",
                    "--permanently"
                ],
            ]
        );
        for kept in ["nick-vm", "orbit-macos-abc", "orbit-task-3", "orbit-task-4"] {
            assert!(host.has_vm(kept), "{kept}");
        }
        // Nothing left to sweep, and an unreadable list is an error that removes nothing.
        assert!(sweep_converge_orphans(&host).unwrap().is_empty());
        host.answer("list", ok("garbage"));
        assert!(sweep_converge_orphans(&host).is_err());
    }

    #[test]
    fn vm_templates_are_the_stopped_vms_that_are_not_ephemeral_clones() {
        let host = FakeHost::default();
        host.answer(
            "list",
            ok(r#"{"vms":[
                {"name":"orbit-macos-b","state":"stopped","id":"1","path":"/x","cpuCount":4,"memoryGB":8},
                {"name":"nick-vm","state":"running"},
                {"name":"orbit-macos-a","state":"stopped"},
                {"name":"orbit-task-1","state":"stopped"},
                {"name":"orbit-converge-work-1","state":"stopped"},
                {"name":"orbit-converge-verify-1","state":"stopped"}]}"#),
        );
        let state = tempfile::tempdir().unwrap();
        assert_eq!(
            vm_templates(&host, state.path()).unwrap().names,
            ["orbit-macos-a", "orbit-macos-b"]
        );
        host.answer("list", exit_error("vmpal is not installed"));
        assert!(vm_templates(&host, state.path()).is_err());
    }

    #[test]
    fn vm_templates_reports_running_templates_separately_and_unverified() {
        let host = FakeHost::default();
        host.answer(
            "list",
            ok(r#"{"vms":[
                {"name":"studio-vm","state":"running","id":"00000000-0000-0000-0000-000000000001"},
                {"name":"orbit-task-7","state":"running","id":"00000000-0000-0000-0000-000000000002"},
                {"name":"mac-base","state":"stopped","id":"00000000-0000-0000-0000-000000000003"}]}"#),
        );
        let state = tempfile::tempdir().unwrap();
        let observed = vm_templates(&host, state.path()).unwrap();
        assert_eq!(observed.names, ["mac-base"]);
        assert_eq!(observed.running, ["studio-vm"]);
        assert!(!observed.verified.contains_key("studio-vm"));
    }

    /// The Hub rolled back from set B to set A, or the refresh to A failed: the template's disk still holds B.
    #[test]
    fn a_template_is_cloned_only_while_its_own_disk_is_verified_for_the_ordered_clis() {
        let disk = "92a3737a-98ba-4d38-b967-a167e863c568";
        let state = tempfile::tempdir().unwrap();
        let listed = |id: &str| {
            ok(&json!({"vms":[{"name":"mac-base","state":"stopped","id":id}]}).to_string())
        };
        let report = |id: &str| {
            let host = FakeHost::default();
            host.answer("list", listed(id));
            vm_templates(&host, state.path()).unwrap().verified
        };
        let clone = |id: &str| {
            let host = FakeHost::with_template("mac-base");
            host.answer("list", listed(id));
            let origin = FakeOrigin::default();
            let services = Services {
                state: state.path(),
                ..services(&origin)
            };
            let mut order = task_order();
            order["vm_template"]["provider_clis"] = json!("a");
            let made = create(&host, &services, &order).map(|_| ());
            (made, host.words())
        };
        let refused = |id: &str| {
            let (made, words) = clone(id);
            assert_eq!(made.unwrap_err().code(), INSTANCE_VM_TEMPLATE_UNVERIFIED);
            assert_eq!(words, ["list"]);
        };

        // Never refreshed, then refreshed by an agent from before the approved set.
        refused(disk);
        std::fs::write(
            state.path().join("provider-template-mac-base.verified"),
            disk.parse::<uuid::Uuid>().unwrap().as_bytes(),
        )
        .unwrap();
        refused(disk);
        assert!(report(disk).is_empty());

        let id = disk.parse().unwrap();
        verified::record(state.path(), "mac-base", id, "b".into()).unwrap();
        assert_eq!(report(disk)["mac-base"], "b");
        refused(disk);

        verified::record(state.path(), "mac-base", id, "a".into()).unwrap();
        assert_eq!(report(disk)["mac-base"], "a");
        clone(disk).0.unwrap();
        // Another disk under the same name inherits no evidence.
        let other = "11111111-98ba-4d38-b967-a167e863c568";
        assert!(report(other).is_empty());
        refused(other);
    }

    #[test]
    fn clone_instances_lists_only_orbit_clones() {
        let host = FakeHost::default();
        host.answer(
            "list",
            ok(&list_of(&[
                "mac-base",
                "orbit-task-2",
                "orbit-task-007",
                "orbit-task-9",
            ])),
        );
        assert_eq!(clone_instances(&host).unwrap(), [2, 9]);
        host.answer("list", ok("garbage"));
        assert!(clone_instances(&host).is_err());
    }
}
