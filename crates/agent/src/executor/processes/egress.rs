//! Docker CDI invokes this createRuntime hook for every start, including daemon recovery and rollback.
//! The OCI annotation belongs to the immutable container definition. The hook runs on the host
//! before the workload, and opens its own netfilter socket after entering the pinned network namespace.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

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

pub(super) fn prepare(
    settings: &roles::Settings,
    input: &DockerInput,
) -> Result<(), orbit_proto::ActionError> {
    if input.egress.is_none() {
        return Ok(());
    }
    let binary = roles::egress::binary(settings);
    let spec = serde_json::json!({
        "cdiVersion": "0.5.0", "kind": format!("orbit.dev/{}", settings.prefix),
        "devices": [{"name": "egress", "containerEdits": {"hooks": [{
            "hookName": "createRuntime", "path": binary, "args": [binary, HOOK], "timeout": 30
        }, { "hookName":"poststart", "path":binary, "args":[binary, CLASSIFY], "timeout":30 }]}}]
    });
    let path = descriptor(settings);
    let bytes = spec.to_string();
    let fail = |detail: String| orbit_proto::ActionError::coded("process.converge_failed", detail);
    NodeNetfilter::classify_process_ports().map_err(|e| fail(e.to_string()))?;
    if fs::read(&path).ok().as_deref() != Some(bytes.as_bytes()) {
        fs::create_dir_all("/etc/cdi")
            .and_then(|()| {
                orbit_host::file_publish(
                    &path,
                    bytes.as_bytes(),
                    orbit_host::FileMode {
                        owner: None,
                        mode: 0o644,
                    },
                )
            })
            .map_err(|e| fail(e.to_string()))?;
    }
    crate::executor::firewall::sync(settings, None).map_err(fail)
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

#[derive(Clone, Copy)]
enum Stage {
    Install,
    Verify,
}

fn apply(target: File, grants: &[EgressGrant], stage: Stage) -> anyhow::Result<()> {
    let rules = process_egress::output(grants)?;
    let host = File::open("/proc/self/ns/net")?;
    let h = host.metadata()?;
    let t = target.metadata()?;
    ensure!(
        (h.dev(), h.ino()) != (t.dev(), t.ino()),
        "Process requires a private network namespace"
    );
    enter(&target)?;
    match stage {
        Stage::Install => NodeNetfilter.replace(&rules)?,
        Stage::Verify => {
            ensure!(
                orbit_firewall::store::matches(&NodeNetfilter.read(&rules.table)?, &rules),
                "Docker Process filter did not read back"
            );
            if grants
                .iter()
                .any(|g| matches!(g.destination, EgressDestination::Address(_)))
            {
                // Docker attaches the veth between OCI create and start. Its group dies with
                // the endpoint. A different container receiving the address has a new veth.
                let peer = netread::process_peer(&host)?;
                enter(&host)?;
                NodeNetfilter::classify_process_ports()?;
                netread::classify_peer(peer)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn run(mode: &str) -> anyhow::Result<()> {
    let state: RuntimeState = serde_json::from_reader(io::stdin().lock().take(1024 * 1024))
        .context("invalid OCI hook state")?;
    let grants: Vec<EgressGrant> = serde_json::from_str(
        state
            .annotations
            .get(EGRESS_ANNOTATION)
            .context("missing Docker Process policy")?,
    )?;
    let target = File::open(format!("/proc/{}/ns/net", state.pid))?;
    apply(
        target,
        &grants,
        if mode == HOOK {
            Stage::Install
        } else {
            Stage::Verify
        },
    )
}

/// OCI poststart errors are advisory. Verify the kernel state before acknowledging activation or rollback.
pub(super) fn verify(found: &orbit_docker::ContainerMeta) -> Result<(), orbit_docker::Failure> {
    let Some((namespace, policy)) = &found.process_network else {
        return Ok(());
    };
    if found.status != "running" {
        return Ok(());
    }
    let failure = orbit_docker::Failure::new("docker.readback_mismatch");
    let grants: Vec<EgressGrant> = serde_json::from_str(policy).map_err(|_| failure)?;
    let ns = File::open(namespace).map_err(|_| failure)?;
    // The short-lived thread owns setns. The executor and its async runtime stay on the host.
    std::thread::Builder::new()
        .spawn(move || apply(ns, &grants, Stage::Verify))
        .map_err(|_| failure)?
        .join()
        .map_err(|_| failure)?
        .map_err(|_| failure)
}
