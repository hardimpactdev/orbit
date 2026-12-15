//! Executes a single bounded GitHub Actions Scale Set job inside a disposable unprivileged Incus
//! container (`action::CI_SCALESET_RUN`).
//!
//! Security and lifecycle invariants:
//! - Dedicated restricted `<prefix>-ci` (`orbit-ci`) ACL and profile: egress ONLY to the node's
//!   bridge egress proxy (`orbit-proxy` on port 3128), reject-all default egress and ingress,
//!   port/IPv4/MAC filtering, `security.privileged=false`, `security.nesting=false`, isolated
//!   unprivileged ID map, zero host mounts, and bounded CPU/memory/process/disk limits.
//! - Verifies the local runner image alias resolves to the exact requested SHA-256 fingerprint.
//! - Refuses if a container with `container_name` already exists (never modifies or deletes
//!   pre-existing containers).
//! - Hands the one-use JIT config to a root-owned in-guest bootstrap script solely over the private
//!   Incus exec stdin WebSocket stream, which exports `ACTIONS_RUNNER_INPUT_JITCONFIG` (Runner
//!   2.339.0 `CommandSettings.cs`) and `exec`s `./run.sh </dev/null` as the unprivileged `runner`
//!   user. Never puts the JIT config in `argv`, Incus config, host files, logs, or receipts.
//! - Runs identity-verified container cleanup on every path including timeout, failure, and
//!   cancellation, refusing to delete any container whose identity markers do not match this run.

use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use orbit_incus::{
    AclRequest, AclRule, CreateRequest, FileOwner, FilePath, Local, LocalCommand, OutputCancel,
    PoolQuery, Power, ProfileQuery, ProfileRead, ProfileRequest, RootDisk,
};
use orbit_proto::scaleset::{
    BOOTSTRAP_PATH, OWNER_KEY, OWNER_VALUE, RUN_ID_KEY, RUNNER_GID, RUNNER_UID, RUNNER_WORKDIR,
    RunRequest, RunResult,
};
use orbit_proto::{ActionError, rpc};
use zeroize::Zeroizing;

const OUTPUT_BYTES: usize = 16 * 1024;
const PROFILE_TIMEOUT_MS: u64 = 60_000;
const CREATE_TIMEOUT_SECS: u64 = 120;
const BOOTSTRAP_TIMEOUT_SECS: u64 = 60;
const EGRESS_PROXY_PORT: u16 = 3128;

/// Protected root-owned in-guest bootstrap script.
///
/// Reads the one-use JIT config from stdin, exports `ACTIONS_RUNNER_INPUT_JITCONFIG` (consumed by
/// GitHub Actions Runner 2.339.0 `CommandSettings.cs`), unsets the temporary variable, closes
/// stdin, and `exec`s `./run.sh` with zero secrets in `argv`.
pub const BOOTSTRAP_SCRIPT: &str = r#"#!/bin/sh
set -eu
umask 077
if [ ! -x ./run.sh ]; then
    echo "orbit-ci-bootstrap: runner ./run.sh missing or not executable" >&2
    exit 65
fi
IFS= read -r jit_config || [ -n "${jit_config:-}" ]
if [ -z "${jit_config:-}" ]; then
    echo "orbit-ci-bootstrap: missing jit config" >&2
    exit 64
fi
export ACTIONS_RUNNER_INPUT_JITCONFIG="$jit_config"
unset jit_config
exec ./run.sh </dev/null
"#;

/// Local Incus environment resolved for a disposable CI runner.
#[derive(Debug, Clone)]
pub struct IncusTarget {
    pub socket: Option<String>,
    pub prefix: String,
    pub project: String,
    pub pool: String,
    pub bridge: String,
    pub bridge_gateway: Ipv4Addr,
    pub isolated: bool,
}

impl IncusTarget {
    /// Dedicated CI ACL name (`orbit-ci` for default prefix `orbit`).
    #[must_use]
    pub fn ci_acl_name(&self) -> String {
        format!("{}-ci", self.prefix)
    }

    /// Dedicated restricted CI profile name (`orbit-ci` for default prefix `orbit`).
    #[must_use]
    pub fn ci_profile_name(&self) -> String {
        format!("{}-ci", self.prefix)
    }

    fn local(&self) -> Local {
        match &self.socket {
            Some(socket) => Local::at(socket),
            None => Local::default(),
        }
    }
}

/// Executes one validated [`RunRequest`] against `target`.
///
/// Both the Technician daemon (`executor::scaleset::run`) and isolated integration tests call this
/// exact function so production code is exercised end-to-end without duplication.
pub fn execute(
    target: &IncusTarget,
    request: &RunRequest,
    cancel: &OutputCancel,
) -> Result<RunResult, ActionError> {
    request
        .validate()
        .map_err(|msg| ActionError::coded("ci.scaleset_input_invalid", msg))?;
    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }

    ensure_and_verify_ci_profile(target)?;
    verify_runner_image(target, &request.image_alias, &request.image_fingerprint)?;
    refuse_if_container_exists(target, &request.container_name)?;

    let pool_driver = read_pool_driver(target)?;
    let root_disk = matches!(pool_driver.as_deref(), Some("zfs" | "btrfs")).then(|| RootDisk {
        pool: target.pool.clone(),
        size: format!("{}GiB", request.limits.root_disk_gib),
    });

    let mut config = BTreeMap::from([
        ("security.privileged".into(), "false".into()),
        ("security.nesting".into(), "false".into()),
        ("limits.cpu".into(), request.limits.cpu.to_string()),
        (
            "limits.memory".into(),
            format!("{}MiB", request.limits.memory_mib),
        ),
        (
            "limits.processes".into(),
            request.limits.processes.to_string(),
        ),
        (OWNER_KEY.into(), OWNER_VALUE.into()),
        (RUN_ID_KEY.into(), request.run_id.clone()),
    ]);
    if target.isolated {
        config.insert("security.idmap.isolated".into(), "true".into());
    }

    // Arm cleanup guard ONLY after confirming the container did not already exist.
    // The guard independently verifies OWNER_KEY, RUN_ID_KEY, and user.source_image before
    // stopping or deleting anything.
    let mut cleanup = CleanupGuard::armed(
        target,
        &request.container_name,
        &request.run_id,
        &request.image_alias,
        Duration::from_secs(request.cleanup_timeout_seconds),
    );

    orbit_incus::instance_create(&CreateRequest {
        socket: target.socket.clone(),
        project: target.project.clone(),
        name: request.container_name.clone(),
        image: request.image_alias.clone(),
        config,
        profiles: Some(vec![target.ci_profile_name()]),
        root: root_disk,
        timeout_seconds: CREATE_TIMEOUT_SECS,
    })
    .map_err(|err| {
        ActionError::coded(
            "ci.runner_create_failed",
            format!("create CI runner container: {}", err.code),
        )
    })?;

    let run_outcome = start_bootstrap_and_run(target, request, cancel);
    let cleanup_outcome = cleanup.verify_and_remove();

    match (run_outcome, cleanup_outcome) {
        (Ok((exit_code, output_tail)), Ok(())) => Ok(RunResult {
            run_id: request.run_id.clone(),
            container_name: request.container_name.clone(),
            runner_name: request.runner_name.clone(),
            image_alias: request.image_alias.clone(),
            image_fingerprint: request.image_fingerprint.clone(),
            exit_code,
            cleanup_verified: true,
            output_tail,
        }),
        (Ok(_), Err(cleanup_err)) => Err(cleanup_err),
        (Err(run_err), Ok(())) => Err(run_err),
        (Err(run_err), Err(cleanup_err)) => {
            tracing::error!(
                container = %request.container_name,
                run_id = %request.run_id,
                cleanup_code = %cleanup_err.code(),
                "CI runner cleanup failed after execution error"
            );
            Err(run_err)
        }
    }
}

fn start_bootstrap_and_run(
    target: &IncusTarget,
    request: &RunRequest,
    cancel: &OutputCancel,
) -> Result<(i64, String), ActionError> {
    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let local = target.local();
    let start_deadline = Instant::now() + Duration::from_secs(BOOTSTRAP_TIMEOUT_SECS);
    local
        .power(
            &target.project,
            &request.container_name,
            Power::Start,
            start_deadline,
        )
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_start_failed",
                format!("start CI runner container: {}", err.code),
            )
        })?;

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let bootstrap_path = FilePath::new(&target.project, &request.container_name, BOOTSTRAP_PATH)
        .map_err(|err| ActionError::coded("ci.runner_bootstrap_failed", err.code))?;
    local
        .publish_file(
            bootstrap_path,
            FileOwner {
                uid: 0,
                gid: 0,
                mode: 0o755,
            },
            BOOTSTRAP_SCRIPT.as_bytes(),
            Instant::now() + Duration::from_secs(BOOTSTRAP_TIMEOUT_SECS),
        )
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_bootstrap_failed",
                format!("install protected CI bootstrap: {}", err.code),
            )
        })?;

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }
    let stdin_line = Zeroizing::new(format!("{}\n", request.jit_config.expose()));
    let argv = [BOOTSTRAP_PATH.to_owned()];
    let cmd = LocalCommand {
        argv: &argv,
        uid: RUNNER_UID,
        gid: RUNNER_GID,
        cwd: RUNNER_WORKDIR,
        stdin: Some(stdin_line.as_bytes()),
        max_output: OUTPUT_BYTES,
    };
    let exec_deadline = Instant::now() + Duration::from_secs(request.timeout_seconds);
    let executed = local.exec_read_stdout_cancellable(
        &target.project,
        &request.container_name,
        &cmd,
        exec_deadline,
        cancel,
        bounded_tail,
    );
    drop(stdin_line);

    if cancel.is_cancelled() {
        return Err(rpc::cancelled());
    }

    let executed = executed.map_err(|err| {
        if err.code == "incus.operation_timeout" {
            ActionError::coded(
                "ci.runner_timeout",
                format!(
                    "CI runner exceeded its {}s execution budget",
                    request.timeout_seconds
                ),
            )
        } else {
            ActionError::coded(
                "ci.runner_exec_failed",
                format!("CI runner execution failed: {}", err.code),
            )
        }
    })?;

    let mut combined = String::from_utf8_lossy(&executed.stdout).into_owned();
    if !executed.stderr.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&String::from_utf8_lossy(&executed.stderr));
    }
    let redacted = redact_runner_output(&combined, request.jit_config.expose());
    Ok((executed.code, redacted))
}

fn redact_runner_output(text: &str, jit_config: &str) -> String {
    let without_jit = orbit_redact::redact_values(text, &[jit_config.to_owned()]);
    orbit_redact::redact_tail_bytes(&without_jit, OUTPUT_BYTES)
}

fn bounded_tail(reader: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(OUTPUT_BYTES);
    let mut chunk = [0_u8; 4096];
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Ok(output);
        }
        let excess = (output.len() + count).saturating_sub(OUTPUT_BYTES);
        if excess > 0 {
            output.drain(..excess);
        }
        output.extend_from_slice(&chunk[..count]);
    }
}

fn ci_egress_rules(gateway: Ipv4Addr) -> Vec<AclRule> {
    vec![AclRule {
        action: "allow".into(),
        state: "enabled".into(),
        description: "Orbit CI: node egress proxy only".into(),
        destination: format!("{gateway}/32"),
        protocol: "tcp".into(),
        destination_port: EGRESS_PROXY_PORT.to_string(),
        ..AclRule::default()
    }]
}

fn ci_nic(bridge: &str, acl_name: &str) -> BTreeMap<String, String> {
    [
        ("type", "nic"),
        ("name", "eth0"),
        ("network", bridge),
        ("security.port_isolation", "true"),
        ("security.ipv4_filtering", "true"),
        ("security.mac_filtering", "true"),
        ("security.acls", acl_name),
        ("security.acls.default.egress.action", "reject"),
        ("security.acls.default.ingress.action", "reject"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

fn ci_no_proxy(gateway: &str) -> String {
    let mut list = format!("localhost,127.0.0.1,::1,{gateway}");
    for domain in orbit_proxy::DEFAULT_PRIVATE_TLDS {
        list.push_str(",.");
        list.push_str(domain);
    }
    list
}

/// Converges and independently verifies the dedicated restricted `orbit-ci` ACL and profile.
pub fn ensure_and_verify_ci_profile(target: &IncusTarget) -> Result<(), ActionError> {
    let acl_name = target.ci_acl_name();
    let profile_name = target.ci_profile_name();

    // Dedicated CI ACL: egress ONLY to orbit-proxy on port 3128 of the bridge gateway; zero ingress.
    orbit_incus::acl_ensure(&AclRequest {
        socket: target.socket.clone(),
        project: "default".into(),
        name: acl_name.clone(),
        timeout_ms: PROFILE_TIMEOUT_MS,
        description: "Orbit CI: restricted egress proxy boundary".into(),
        egress: ci_egress_rules(target.bridge_gateway),
        ingress: Vec::new(),
        ..AclRequest::default()
    })
    .map_err(|err| {
        ActionError::coded(
            "ci.runner_profile_failed",
            format!("ensure CI ACL {acl_name}: {}", err.code),
        )
    })?;

    let gateway = target.bridge_gateway.to_string();
    let proxy = format!("http://{gateway}:{EGRESS_PROXY_PORT}");
    let no_proxy = ci_no_proxy(&gateway);
    let config = BTreeMap::from([
        ("security.privileged".into(), "false".into()),
        ("security.nesting".into(), "false".into()),
        ("environment.HTTP_PROXY".into(), proxy.clone()),
        ("environment.HTTPS_PROXY".into(), proxy.clone()),
        ("environment.http_proxy".into(), proxy.clone()),
        ("environment.https_proxy".into(), proxy),
        ("environment.NO_PROXY".into(), no_proxy.clone()),
        ("environment.no_proxy".into(), no_proxy),
        ("environment.NODE_USE_ENV_PROXY".into(), "1".into()),
    ]);
    let devices = BTreeMap::from([
        (
            "root".into(),
            BTreeMap::from([
                ("type".into(), "disk".into()),
                ("path".into(), "/".into()),
                ("pool".into(), target.pool.clone()),
            ]),
        ),
        ("eth0".into(), ci_nic(&target.bridge, &acl_name)),
    ]);

    orbit_incus::profile_ensure(&ProfileRequest {
        socket: target.socket.clone(),
        project: target.project.clone(),
        name: profile_name.clone(),
        timeout_ms: PROFILE_TIMEOUT_MS,
        description: Some("Orbit CI: restricted unprivileged runner profile".into()),
        config,
        devices,
        host_sources: Vec::new(),
        ..ProfileRequest::default()
    })
    .map_err(|err| {
        ActionError::coded(
            "ci.runner_profile_failed",
            format!("ensure CI profile {profile_name}: {}", err.code),
        )
    })?;

    verify_ci_profile(target, &profile_name, &acl_name)
}

fn verify_ci_profile(
    target: &IncusTarget,
    profile_name: &str,
    acl_name: &str,
) -> Result<(), ActionError> {
    let read = orbit_incus::profile_read(&ProfileQuery {
        socket: target.socket.clone(),
        project: target.project.clone(),
        name: profile_name.to_owned(),
        timeout_ms: PROFILE_TIMEOUT_MS,
    })
    .map_err(|err| {
        ActionError::coded(
            "ci.runner_profile_invalid",
            format!("read CI profile {profile_name}: {}", err.code),
        )
    })?;

    let ProfileRead::Present {
        config, devices, ..
    } = read
    else {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI profile {profile_name} is absent"),
        ));
    };

    if config.get("security.privileged").map(String::as_str) != Some("false")
        || config.get("security.nesting").map(String::as_str) != Some("false")
        || config.keys().any(|k| k.starts_with("raw."))
    {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI profile {profile_name} violates non-privileged/non-nesting invariants"),
        ));
    }

    // Refuse any host mount or extra device beyond root disk + isolated eth0 NIC.
    if devices.len() != 2 || !devices.contains_key("root") || !devices.contains_key("eth0") {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI profile {profile_name} must declare only root disk and eth0 NIC"),
        ));
    }
    for (dev_name, props) in &devices {
        if props.get("source").is_some_and(|src| src.starts_with('/')) {
            return Err(ActionError::coded(
                "ci.runner_profile_invalid",
                format!("CI profile {profile_name} device {dev_name} mounts a host path"),
            ));
        }
    }
    let Some(eth0) = devices.get("eth0") else {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            "CI profile missing eth0",
        ));
    };
    let eth0_ok = eth0.get("type").map(String::as_str) == Some("nic")
        && eth0.get("network").map(String::as_str) == Some(target.bridge.as_str())
        && eth0.get("security.port_isolation").map(String::as_str) == Some("true")
        && eth0.get("security.ipv4_filtering").map(String::as_str) == Some("true")
        && eth0.get("security.mac_filtering").map(String::as_str) == Some("true")
        && eth0.get("security.acls").map(String::as_str) == Some(acl_name)
        && eth0
            .get("security.acls.default.egress.action")
            .map(String::as_str)
            == Some("reject")
        && eth0
            .get("security.acls.default.ingress.action")
            .map(String::as_str)
            == Some("reject");
    if !eth0_ok {
        return Err(ActionError::coded(
            "ci.runner_profile_invalid",
            format!("CI profile {profile_name} eth0 lacks required egress isolation or ACL"),
        ));
    }

    Ok(())
}

fn verify_runner_image(
    target: &IncusTarget,
    image_alias: &str,
    expected_fingerprint: &str,
) -> Result<(), ActionError> {
    let local = target.local();
    let deadline = Instant::now() + Duration::from_secs(30);
    let alias = local
        .image_alias(&target.project, image_alias, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("read runner image alias {image_alias}: {}", err.code),
            )
        })?
        .ok_or_else(|| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("runner image alias {image_alias} does not exist"),
            )
        })?;
    if alias.fingerprint != expected_fingerprint {
        return Err(ActionError::coded(
            "ci.runner_image_unverified",
            format!(
                "runner image alias {image_alias} fingerprint mismatch (expected {expected_fingerprint})"
            ),
        ));
    }
    let exists = local
        .image_exists(&target.project, expected_fingerprint, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_image_unverified",
                format!("verify runner image {expected_fingerprint}: {}", err.code),
            )
        })?;
    if !exists {
        return Err(ActionError::coded(
            "ci.runner_image_unverified",
            format!("runner image {expected_fingerprint} is absent"),
        ));
    }
    Ok(())
}

fn refuse_if_container_exists(
    target: &IncusTarget,
    container_name: &str,
) -> Result<(), ActionError> {
    let deadline = Instant::now() + Duration::from_secs(30);
    match target
        .local()
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.incus_unavailable", err.code))?
    {
        None => Ok(()),
        Some(_) => Err(ActionError::coded(
            "ci.runner_name_exists",
            format!("container {container_name} already exists; refusing to reuse or overwrite it"),
        )),
    }
}

fn read_pool_driver(target: &IncusTarget) -> Result<Option<String>, ActionError> {
    let read = orbit_incus::pool_read(&PoolQuery {
        socket: target.socket.clone(),
        pool: target.pool.clone(),
        timeout_ms: 30_000,
    });
    match read {
        Ok(pool) => Ok(Some(pool.driver)),
        Err(err) if err.code == "incus.pool_missing" => Ok(None),
        Err(err) => Err(ActionError::coded(
            "ci.incus_unavailable",
            format!("read storage pool {}: {}", target.pool, err.code),
        )),
    }
}

/// RAII cleanup guard ensuring disposable CI containers are verified for run ownership and
/// removed on every exit path, including timeout, failure, cancellation, or unwind.
struct CleanupGuard<'a> {
    target: &'a IncusTarget,
    container_name: String,
    run_id: String,
    image_alias: String,
    cleanup_timeout: Duration,
    armed: bool,
}

impl<'a> CleanupGuard<'a> {
    fn armed(
        target: &'a IncusTarget,
        container_name: &str,
        run_id: &str,
        image_alias: &str,
        cleanup_timeout: Duration,
    ) -> Self {
        Self {
            target,
            container_name: container_name.to_owned(),
            run_id: run_id.to_owned(),
            image_alias: image_alias.to_owned(),
            cleanup_timeout,
            armed: true,
        }
    }

    fn verify_and_remove(&mut self) -> Result<(), ActionError> {
        if !self.armed {
            return Ok(());
        }
        self.armed = false;
        cleanup_owned_container(
            self.target,
            &self.container_name,
            &self.run_id,
            &self.image_alias,
            self.cleanup_timeout,
        )
    }
}

impl Drop for CleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed
            && let Err(err) = self.verify_and_remove()
        {
            tracing::error!(
                container = %self.container_name,
                run_id = %self.run_id,
                code = %err.code(),
                "best-effort CI runner cleanup failed on drop"
            );
        }
    }
}

/// Verifies ownership identity markers on `container_name`, force-stops if running, deletes it,
/// and confirms it reads back as absent. Refuses to touch any container whose identity markers do
/// not match `(OWNER_VALUE, run_id, image_alias)`.
pub fn cleanup_owned_container(
    target: &IncusTarget,
    container_name: &str,
    run_id: &str,
    image_alias: &str,
    timeout: Duration,
) -> Result<(), ActionError> {
    let deadline = Instant::now() + timeout;
    let local = target.local();
    let Some(container) = local
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.runner_cleanup_failed", err.code))?
    else {
        return Ok(());
    };

    let owner_ok = container.config.get(OWNER_KEY).map(String::as_str) == Some(OWNER_VALUE);
    let run_ok = container.config.get(RUN_ID_KEY).map(String::as_str) == Some(run_id);
    let image_ok = container
        .config
        .get("user.source_image")
        .map(String::as_str)
        == Some(image_alias);
    if !(owner_ok && run_ok && image_ok) {
        return Err(ActionError::coded(
            "ci.runner_cleanup_identity_mismatch",
            format!(
                "refusing to delete container {container_name}: ownership identity does not match run {run_id}"
            ),
        ));
    }

    if !container.is_stopped() {
        local
            .power(&target.project, container_name, Power::Kill, deadline)
            .map_err(|err| {
                ActionError::coded(
                    "ci.runner_cleanup_failed",
                    format!("force-stop CI runner {container_name}: {}", err.code),
                )
            })?;
    }

    local
        .delete_instance(&target.project, container_name, deadline)
        .map_err(|err| {
            ActionError::coded(
                "ci.runner_cleanup_failed",
                format!("delete CI runner {container_name}: {}", err.code),
            )
        })?;

    match local
        .builder(&target.project, container_name, deadline)
        .map_err(|err| ActionError::coded("ci.runner_cleanup_failed", err.code))?
    {
        None => Ok(()),
        Some(_) => Err(ActionError::coded(
            "ci.runner_cleanup_failed",
            format!("CI runner {container_name} still exists after deletion"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use orbit_incus::fake::{ExecReply, Fake};
    use orbit_proto::scaleset::{JitConfig, ResourceLimits};
    use serde_json::json;

    use super::*;

    const FP: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const CANARY_JIT: &str = "eyJ0b2tlbiI6InNlY3JldC1qaXQtY2FuYXJ5LTk4NzY1NDMyMSJ9";

    fn setup_fake_incus() -> (Fake, IncusTarget) {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/orbit-instances",
            json!({
                "name": "orbit-instances",
                "config": {
                    "features.profiles": "true",
                    "features.images": "true",
                    "restricted": "true",
                    "restricted.containers.privilege": "isolated"
                }
            }),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "btrfs", "config": {}}),
        );
        fake.insert(
            "/1.0/images/aliases/orbit-ci-runner-2.339.0?project=orbit-instances",
            json!({"name": "orbit-ci-runner-2.339.0", "target": FP}),
        );
        fake.insert(
            &format!("/1.0/images/{FP}?project=orbit-instances"),
            json!({"fingerprint": FP}),
        );
        let target = IncusTarget {
            socket: Some(fake.socket()),
            prefix: "orbit".into(),
            project: "orbit-instances".into(),
            pool: "orbit-instances".into(),
            bridge: "orbitinst0".into(),
            bridge_gateway: Ipv4Addr::new(10, 253, 0, 1),
            isolated: true,
        };
        (fake, target)
    }

    fn sample_request() -> RunRequest {
        RunRequest {
            run_id: "proof-run-42".into(),
            container_name: "orbit-ci-proof42".into(),
            runner_name: "orbit-ci-runner-42".into(),
            image_alias: "orbit-ci-runner-2.339.0".into(),
            image_fingerprint: FP.into(),
            jit_config: JitConfig::try_new(CANARY_JIT.into()).unwrap(),
            limits: ResourceLimits::default(),
            timeout_seconds: 30,
            cleanup_timeout_seconds: 30,
        }
    }

    #[test]
    fn full_lifecycle_uses_restricted_profile_private_stdin_handoff_and_verified_cleanup() {
        let (fake, target) = setup_fake_incus();
        fake.on_exec(|_instance, argv| {
            if argv.first().map(String::as_str) == Some("mv") {
                return ExecReply {
                    code: 0,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                };
            }
            ExecReply {
                code: 0,
                stdout: format!(
                    "Runner 2.339.0 completed\nACTIONS_RUNNER_INPUT_JITCONFIG={CANARY_JIT}\n"
                )
                .into_bytes(),
                stderr: b"ghs_abcdefghijklmnopqrstuvwxyz123456\n".to_vec(),
            }
        });

        let req = sample_request();
        let cancel = OutputCancel::default();
        let res = execute(&target, &req, &cancel).expect("execution succeeds");
        assert_eq!(res.exit_code, 0);
        assert!(res.cleanup_verified);
        assert!(!res.output_tail.contains(CANARY_JIT), "{}", res.output_tail);
        assert!(
            !res.output_tail
                .contains("ghs_abcdefghijklmnopqrstuvwxyz123456"),
            "{}",
            res.output_tail
        );
        assert!(res.output_tail.contains("Runner 2.339.0 completed"));

        // Verify restricted orbit-ci ACL & profile.
        let acl = fake
            .doc("/1.0/network-acls/orbit-ci?project=default")
            .expect("orbit-ci ACL created");
        assert_eq!(acl["egress"].as_array().unwrap().len(), 1);
        assert_eq!(acl["egress"][0]["destination"], "10.253.0.1/32");
        assert_eq!(acl["egress"][0]["destination_port"], "3128");
        assert_eq!(acl["ingress"].as_array().unwrap().len(), 0);

        let profile = fake
            .doc("/1.0/profiles/orbit-ci?project=orbit-instances")
            .expect("orbit-ci profile created");
        assert_eq!(profile["config"]["security.privileged"], "false");
        assert_eq!(profile["config"]["security.nesting"], "false");
        assert_eq!(profile["devices"]["eth0"]["security.acls"], "orbit-ci");
        assert_eq!(
            profile["devices"]["eth0"]["security.acls.default.egress.action"],
            "reject"
        );
        assert_eq!(
            profile["devices"]["eth0"]["security.acls.default.ingress.action"],
            "reject"
        );
        assert_eq!(profile["devices"].as_object().unwrap().len(), 2);

        // Verify container was created with ONLY orbit-ci profile, unprivileged bounds, identity
        // markers, and zero secrets in any Incus API call or argv.
        let calls = fake.calls();
        for call in &calls {
            let serialized = serde_json::to_string(&call.body).unwrap();
            assert!(
                !serialized.contains(CANARY_JIT),
                "JIT config leaked into Incus call {} {}: {serialized}",
                call.method,
                call.target
            );
        }
        let create = calls
            .iter()
            .find(|c| c.method == "POST" && c.target == "/1.0/instances?project=orbit-instances")
            .expect("instance created");
        assert_eq!(create.body["profiles"], json!(["orbit-ci"]));
        assert_eq!(create.body["config"]["security.privileged"], "false");
        assert_eq!(create.body["config"]["security.nesting"], "false");
        assert_eq!(create.body["config"]["security.idmap.isolated"], "true");
        assert_eq!(create.body["config"][OWNER_KEY], OWNER_VALUE);
        assert_eq!(create.body["config"][RUN_ID_KEY], "proof-run-42");

        // Verify bootstrap exec used unprivileged uid/gid 1001, zero secrets in argv, and passed
        // JIT config solely over private stdin WebSocket.
        let bootstrap_exec = calls
            .iter()
            .find(|c| {
                c.method == "POST"
                    && c.target == "/1.0/instances/orbit-ci-proof42/exec?project=orbit-instances"
                    && c.body["command"] == json!([BOOTSTRAP_PATH])
            })
            .expect("bootstrap exec recorded");
        assert_eq!(bootstrap_exec.body["user"], RUNNER_UID);
        assert_eq!(bootstrap_exec.body["group"], RUNNER_GID);
        assert_eq!(bootstrap_exec.body["cwd"], RUNNER_WORKDIR);

        let stdins = fake.exec_stdins();
        let (_, _, handed_off) = stdins
            .iter()
            .find(|(inst, argv, _)| {
                inst == "orbit-ci-proof42" && argv == &[BOOTSTRAP_PATH.to_owned()]
            })
            .expect("stdin handoff recorded");
        assert_eq!(
            String::from_utf8_lossy(handed_off),
            format!("{CANARY_JIT}\n")
        );

        // Verify container was deleted and is absent.
        assert!(
            fake.doc("/1.0/instances/orbit-ci-proof42?project=orbit-instances")
                .is_none(),
            "disposable CI container must be removed"
        );
    }

    #[test]
    fn refuses_existing_container_name_without_touching_or_deleting_it() {
        let (fake, target) = setup_fake_incus();
        let existing_key = "/1.0/instances/orbit-ci-proof42?project=orbit-instances";
        fake.insert(
            existing_key,
            json!({
                "name": "orbit-ci-proof42",
                "status": "Running",
                "config": {"user.source_image": "some-other-image"}
            }),
        );

        let err = execute(&target, &sample_request(), &OutputCancel::default()).unwrap_err();
        assert_eq!(err.code(), "ci.runner_name_exists");
        assert!(
            fake.doc(existing_key).is_some(),
            "pre-existing container must never be deleted"
        );
        assert!(
            !fake.calls().iter().any(|c| c.method == "DELETE"),
            "no delete call may run on existing-name refusal"
        );
    }

    #[test]
    fn refuses_missing_or_mismatched_image_fingerprint() {
        let (fake, target) = setup_fake_incus();
        let mut bad = sample_request();
        bad.image_fingerprint = "f".repeat(64);
        let err = execute(&target, &bad, &OutputCancel::default()).unwrap_err();
        assert_eq!(err.code(), "ci.runner_image_unverified");
        assert!(
            !fake
                .calls()
                .iter()
                .any(|c| c.target.starts_with("/1.0/instances?")),
            "no container may be created when image fingerprint mismatches"
        );
    }

    #[test]
    fn cleanup_refuses_to_delete_container_with_mismatched_identity_markers() {
        let (fake, target) = setup_fake_incus();
        let key = "/1.0/instances/orbit-ci-proof42?project=orbit-instances";
        fake.insert(
            key,
            json!({
                "name": "orbit-ci-proof42",
                "status": "Running",
                "config": {
                    "user.source_image": "orbit-ci-runner-2.339.0",
                    OWNER_KEY: OWNER_VALUE,
                    RUN_ID_KEY: "different-run-id"
                }
            }),
        );

        let err = cleanup_owned_container(
            &target,
            "orbit-ci-proof42",
            "proof-run-42",
            "orbit-ci-runner-2.339.0",
            Duration::from_secs(10),
        )
        .unwrap_err();
        assert_eq!(err.code(), "ci.runner_cleanup_identity_mismatch");
        assert!(
            fake.doc(key).is_some(),
            "container owned by another run must never be deleted"
        );
    }

    #[test]
    fn cancellation_still_cleans_up_created_container() {
        let (fake, target) = setup_fake_incus();
        let signal = Arc::new(OutputCancel::default());
        let cancel_on_exec = Arc::clone(&signal);
        fake.on_exec(move |_inst, argv| {
            if argv.first().map(String::as_str) == Some("mv") {
                // Simulate cancellation arriving right after bootstrap install before runner exec.
                cancel_on_exec.cancel();
            }
            ExecReply {
                code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            }
        });

        let err = execute(&target, &sample_request(), &signal).unwrap_err();
        assert_eq!(err.code(), rpc::CANCELLED);
        assert!(
            fake.doc("/1.0/instances/orbit-ci-proof42?project=orbit-instances")
                .is_none(),
            "cancelled run must still delete its disposable container"
        );
    }
}
