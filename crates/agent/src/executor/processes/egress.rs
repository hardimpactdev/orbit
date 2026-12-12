//! Docker CDI invokes this createRuntime hook for every start, including daemon recovery and rollback.
//! The OCI annotation belongs to the immutable container definition. The hook runs on the host
//! before the workload, and opens its own netfilter socket after entering the pinned network namespace.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, ensure};
use orbit_firewall::{
    kernel::NodeNetfilter, netread, policy::process_egress, store::Netfilter as _,
};
use orbit_proto::docker::{EGRESS_ANNOTATION, EgressDestination, EgressGrant};
use serde::Deserialize;

use super::docker::DockerInput;
use crate::executor::roles;

pub(crate) const CLASSIFY: &str = "docker-process-port";
pub(crate) const HOOK: &str = "docker-process-egress";

pub(super) fn device(prefix: &str) -> String {
    format!("orbit.dev/{prefix}=egress")
}

pub(crate) fn descriptor(settings: &roles::Settings) -> std::path::PathBuf {
    Path::new("/etc/cdi").join(format!("{}-process-egress.json", settings.prefix))
}

// A published hook ABI remains available after `current` changes or a release is pruned.
// Change the versioned filename when changing the hook implementation.
fn preserve_hook(directory: &Path, source: &Path) -> io::Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(directory)?;
    // The persistent directory and ABI entry must be controlled by the installing agent.
    let trusted = |meta: &fs::Metadata| {
        // SAFETY: geteuid has no preconditions.
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0
    };
    let dir = fs::symlink_metadata(directory)?;
    if !dir.is_dir() || !trusted(&dir) {
        return Err(io::Error::other("untrusted CDI hook directory"));
    }
    let path = directory.join("process-egress-v1");
    if !path.try_exists()? {
        let mut candidate = tempfile::NamedTempFile::new_in(directory)?;
        io::copy(&mut File::open(source)?, candidate.as_file_mut())?;
        candidate
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o555))?;
        candidate.as_file().sync_all()?;
        match candidate.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.error),
        }
        File::open(directory)?.sync_all()?;
    }
    let exe = fs::symlink_metadata(&path)?;
    if !exe.is_file() || !trusted(&exe) || exe.mode() & 0o111 == 0 {
        return Err(io::Error::other("untrusted CDI hook executable"));
    }
    Ok(path)
}

pub(crate) fn install_hook(settings: &roles::Settings) -> io::Result<()> {
    let binary = preserve_hook(
        &Path::new("/usr/local/libexec").join(&settings.prefix),
        Path::new("/proc/self/exe"),
    )?;
    let spec = serde_json::json!({
        "cdiVersion": "0.5.0", "kind": format!("orbit.dev/{}", settings.prefix),
        "devices": [{"name": "egress", "containerEdits": {"hooks": [{
            "hookName": "createRuntime", "path": binary, "args": [binary, HOOK], "timeout": 30
        }]}}]
    });
    orbit_atomic_file::Publish::new(0o644)
        .create_parent(0o755)
        .write_if_changed(&descriptor(settings), spec.to_string().as_bytes())
        .map(drop)
}

pub(super) fn prepare(
    settings: &roles::Settings,
    input: &DockerInput,
) -> Result<(), orbit_proto::ActionError> {
    if input.egress.is_some() {
        let fail =
            |detail: String| orbit_proto::ActionError::coded("process.candidate_invalid", detail);
        orbit_docker::reconcile::run(Duration::from_secs(10), async |client| {
            client.require_cdi(Path::new("/etc/cdi")).await
        })
        .map_err(|error| fail(error.to_string()))?;
        install_hook(settings).map_err(|e| fail(e.to_string()))?;
        crate::executor::firewall::prepare_process_ports(settings).map_err(fail)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct RuntimeState {
    pid: std::num::NonZeroU32,
    annotations: BTreeMap<String, String>,
}

fn enter(namespace: &File) -> io::Result<()> {
    // SAFETY: the live fd pins an nsfs network namespace; this standalone hook is single-threaded.
    if unsafe { libc::setns(namespace.as_raw_fd(), libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn verify_namespace(target: File, grants: &[EgressGrant], timeout: Duration) -> anyhow::Result<()> {
    let rules = process_egress::output(grants)?;
    let host = enter_process(&target)?;
    ensure!(
        orbit_firewall::store::matches(&NodeNetfilter.read(&rules.table)?, &rules),
        "Docker Process filter did not read back"
    );
    if private(grants) {
        let peer = netread::process_peer(&host, timeout)?;
        enter(&host)?;
        netread::classify_peer(peer, &target)?;
    }
    Ok(())
}

fn private(grants: &[EgressGrant]) -> bool {
    grants
        .iter()
        .any(|g| matches!(g.destination, EgressDestination::Address(_)))
}

fn enter_process(target: &File) -> anyhow::Result<File> {
    let host = File::open("/proc/self/ns/net")?;
    let h = host.metadata()?;
    let t = target.metadata()?;
    ensure!(
        (h.dev(), h.ino()) != (t.dev(), t.ino()),
        "Process requires a private network namespace"
    );
    enter(target)?;
    Ok(host)
}

pub(crate) fn run(mode: &str) -> anyhow::Result<()> {
    if mode == CLASSIFY {
        let grants = serde_json::from_str::<Vec<EgressGrant>>(
            &std::env::args().nth(2).context("missing policy")?,
        )?;
        let ns = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let result = verify_namespace(ns, &grants, Duration::from_secs(30));
        if let Err(error) = &result
            && let Ok(log) = std::os::unix::net::UnixDatagram::unbound()
        {
            let _ = log.send_to(
                format!("<11>orbit-agent: private Process endpoint verification failed: {error}")
                    .as_bytes(),
                "/dev/log",
            );
        }
        return result;
    }
    let state: RuntimeState = serde_json::from_reader(io::stdin().lock().take(1024 * 1024))
        .context("invalid OCI hook state")?;
    let grants: Vec<EgressGrant> = serde_json::from_str(
        state
            .annotations
            .get(EGRESS_ANNOTATION)
            .context("missing Docker Process policy")?,
    )?;
    let target = File::open(format!("/proc/{}/ns/net", state.pid))?;
    let rules = process_egress::output(&grants)?;
    let host = enter_process(&target)?;
    NodeNetfilter.replace(&rules)?;
    if private(&grants) {
        // runc returns from create before Docker attaches networking. Let creation proceed,
        // keeping a descriptor (never a PID lookup) for exactly the filtered namespace.
        enter(&host)?;
        Command::new("/proc/self/exe")
            .arg(CLASSIFY)
            .arg(serde_json::to_string(&grants)?)
            .stdin(Stdio::from(target))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

/// Verify and classify synchronously before acknowledging an Orbit start or rollback.
pub(super) fn verify(found: &orbit_docker::ContainerMeta) -> Result<(), orbit_docker::Failure> {
    let failure = orbit_docker::Failure::new("docker.readback_mismatch");
    let Some((namespace, policy)) = &found.process_network else {
        return if found
            .labels
            .get(super::docker::KIND)
            .is_some_and(|kind| kind == super::docker::CONFINED_KIND)
        {
            Err(failure)
        } else {
            Ok(())
        };
    };
    if found.status != "running" {
        return Ok(());
    }
    let grants: Vec<EgressGrant> = serde_json::from_str(policy).map_err(|_| failure)?;
    let ns = File::open(namespace).map_err(|_| failure)?;
    // The short-lived thread owns setns. The executor and its async runtime stay on the host.
    std::thread::Builder::new()
        .spawn(move || verify_namespace(ns, &grants, Duration::ZERO))
        .map_err(|_| failure)?
        .join()
        .map_err(|_| failure)?
        .map_err(|_| failure)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_rollback_and_pruning_leave_the_published_hook_executable() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join("current");
        fs::write(&current, b"hook-capable").unwrap();
        let libexec = dir.path().join("libexec");
        let hook = preserve_hook(&libexec, &current).unwrap();
        fs::write(&current, b"old serve-only agent").unwrap();
        assert_eq!(preserve_hook(&libexec, &current).unwrap(), hook);
        fs::remove_file(current).unwrap();
        assert_eq!(fs::read(&hook).unwrap(), b"hook-capable");
        assert_eq!(fs::metadata(hook).unwrap().mode() & 0o777, 0o555);
    }
}
