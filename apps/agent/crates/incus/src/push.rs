//! Push one resource between Incus servers using the CLI's migration protocol.

use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tempfile::TempDir;

use crate::{connect, input, Failure, NAME};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Destination {
    remote: String,
    address: SocketAddr,
    certificate: String,
    client_config: PathBuf,
    project: String,
}

/// Identity observed by the source through authenticated Incus TLS.
#[derive(Debug, Serialize)]
pub struct RemoteIdentity {
    address: SocketAddr,
    trusted: bool,
}

/// Verify an isolated remote pin and the local Incus client's trust on that remote.
///
/// # Errors
/// Refuses malformed inputs, a certificate or address mismatch, or an untrusted client.
pub fn remote_read(raw: &Value) -> Result<RemoteIdentity, Failure> {
    let remote: Destination = input(raw)?;
    let _stage = remote.stage(&[], 3)?;
    Ok(RemoteIdentity {
        address: remote.address,
        trusted: true,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    destination: Destination,
    source_project: String,
    source_pool: String,
    source_name: String,
    target_pool: String,
    target_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Instance {
    destination: Destination,
    source_project: String,
    source_name: String,
    target_name: String,
    nic: String,
    nic_acl: String,
    disk: Option<Disk>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    name: String,
    source: String,
}

fn invalid(detail: &'static str) -> Failure {
    Failure::new("incus.input_invalid", detail)
}

fn failed(detail: &'static str) -> Failure {
    Failure::new("incus.push_failed", detail)
}

fn exact_pem(value: &str) -> bool {
    let Some(body) = value
        .trim()
        .strip_prefix("-----BEGIN CERTIFICATE-----\n")
        .and_then(|pem| pem.strip_suffix("\n-----END CERTIFICATE-----"))
    else {
        return false;
    };
    !body.is_empty()
        && value.len() <= 16_384
        && body
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=' | b'\n'))
}

impl Destination {
    fn stage(&self, names: &[&str], timeout_seconds: u32) -> Result<TempDir, Failure> {
        if self.address.ip().is_unspecified()
            || self.address.port() == 0
            || matches!(self.remote.as_str(), "local" | "images")
            || !self.client_config.is_absolute()
            || !self.client_config.to_str().is_some_and(crate::plain_path)
            || !exact_pem(&self.certificate)
            || [self.remote.as_str(), self.project.as_str()]
                .into_iter()
                .chain(names.iter().copied())
                .any(|name| !NAME.is_match(name))
        {
            return Err(invalid(
                "invalid remote, certificate, client configuration or resource name",
            ));
        }

        let stage = tempfile::Builder::new()
            .prefix("incus-migration-")
            .tempdir_in("/run")
            .map_err(|_| failed("cannot stage Incus configuration"))?;
        let config = json!({
            "default-remote": "local",
            "remotes": {
                (self.remote.clone()): {
                    "addr": format!("https://{}", self.address),
                    "protocol": "incus",
                    "auth_type": "tls",
                    "public": false,
                },
            },
        });
        fs::write(stage.path().join("config.yml"), config.to_string())
            .and_then(|()| fs::create_dir(stage.path().join("servercerts")))
            .and_then(|()| {
                fs::write(
                    stage
                        .path()
                        .join("servercerts")
                        .join(format!("{}.crt", self.remote)),
                    &self.certificate,
                )
            })
            // A nonempty client CA replaces the system CA pool in Incus. We pin the same certificate there.
            .and_then(|()| fs::write(stage.path().join("client.ca"), &self.certificate))
            .and_then(|()| {
                symlink(
                    self.client_config.join("client.crt"),
                    stage.path().join("client.crt"),
                )
            })
            .and_then(|()| {
                symlink(
                    self.client_config.join("client.key"),
                    stage.path().join("client.key"),
                )
            })
            .map_err(|_| failed("cannot prepare pinned Incus configuration"))?;
        let reply = run(
            stage.path(),
            timeout_seconds,
            &["query", &format!("{}:/1.0", self.remote)],
        )?;
        let server: Value = serde_json::from_slice(&reply.stdout)
            .map_err(|_| failed("cannot read the remote Incus identity"))?;
        if !reply.status.success()
            || server["auth"] != "trusted"
            || server["environment"]["certificate"].as_str().map(str::trim)
                != Some(self.certificate.trim())
        {
            return Err(failed("the remote Incus identity or client trust differs"));
        }
        Ok(stage)
    }

    fn qualify(&self, stage: &Path) -> Result<(), Failure> {
        let output = run(
            stage,
            30,
            &[
                "query",
                &format!("{}:/1.0/projects/{}", self.remote, self.project),
            ],
        )?;
        let project: Value = serde_json::from_slice(&output.stdout)
            .map_err(|_| failed("cannot read the destination Incus project"))?;
        if !output.status.success()
            || project["name"] != self.project
            || project["config"]["features.storage.volumes"] != "true"
        {
            return Err(failed("the destination project does not own its volumes"));
        }
        Ok(())
    }
}

fn run(stage: &Path, seconds: u32, arguments: &[&str]) -> Result<Output, Failure> {
    Command::new("/usr/bin/timeout")
        .arg("--kill-after=5s")
        .arg(format!("{seconds}s"))
        .arg("/usr/bin/incus")
        .args(arguments)
        .env_clear()
        .env("INCUS_CONF", stage)
        .env("INCUS_GLOBAL_CONF", stage)
        .env("XDG_CACHE_HOME", stage)
        .env("LANG", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|_| failed("cannot start the Incus client"))
}

/// Push and refresh one custom volume with its snapshots on the pinned remote.
///
/// # Errors
/// Refuses invalid names, a TLS or project mismatch, or an unsuccessful copy.
pub fn volume_push(raw: &Value) -> Result<u32, Failure> {
    let order: Volume = input(raw)?;
    let dest = &order.destination;
    let stage = dest.stage(
        &[
            &order.source_project,
            &order.source_pool,
            &order.source_name,
            &order.target_pool,
            &order.target_name,
        ],
        30,
    )?;
    let daemon = connect(None, 30_000, &[])?;
    crate::volume::owns_storage(&daemon, &order.source_project)?;
    dest.qualify(stage.path())?;
    let source = format!("{}/{}", order.source_pool, order.source_name);
    let target = format!(
        "{}:{}/{}",
        dest.remote, order.target_pool, order.target_name
    );
    let deadline = Instant::now() + Duration::from_secs(1200);
    for attempt in 0..=5 {
        let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
        if remaining == 0 {
            break;
        }
        let output = run(
            stage.path(),
            u32::try_from(remaining).map_err(|_| failed("volume refresh deadline overflow"))?,
            &[
                "storage",
                "volume",
                "copy",
                &source,
                &target,
                "--refresh",
                "--mode=push",
                "--project",
                &order.source_project,
                "--target-project",
                &dest.project,
            ],
        )?;
        if output.status.success() {
            return Ok(1);
        }
        if attempt == 5
            || !String::from_utf8_lossy(&output.stderr).contains("Failed freezing filesystem")
        {
            break;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
    Err(failed("Incus could not refresh the remote volume"))
}

/// Push and refresh one instance on the pinned remote with the supplied NIC and disk remap.
///
/// # Errors
/// Refuses invalid names, an identity mismatch, a running destination, or an unsuccessful copy.
pub fn instance_push(raw: &Value) -> Result<u32, Failure> {
    let order: Instance = input(raw)?;
    let dest = &order.destination;
    let mut names = vec![
        order.source_project.as_str(),
        &order.source_name,
        &order.target_name,
        &order.nic,
        &order.nic_acl,
    ];
    if let Some(disk) = &order.disk {
        names.extend([disk.name.as_str(), &disk.source]);
    }
    let stage = dest.stage(&names, 30)?;
    let remote = format!("{}:", dest.remote);
    let filter = format!("^{}$", regex::escape(&order.target_name));
    let output = run(
        stage.path(),
        30,
        &[
            "list",
            &remote,
            &filter,
            "--project",
            &dest.project,
            "--format=json",
        ],
    )?;
    let instances: Vec<Value> = serde_json::from_slice(&output.stdout)
        .map_err(|_| failed("cannot read the remote Incus instance state"))?;
    if !output.status.success()
        || instances.iter().any(|instance| {
            instance["name"] != order.target_name || instance["status"] != "Stopped"
        })
    {
        return Err(failed("the remote instance is not stopped"));
    }
    let target = format!("{remote}{}", order.target_name);
    let clear = format!("{},ipv4.address=", order.nic);
    let acl = format!("{},security.acls={}", order.nic, order.nic_acl);
    let disk = order
        .disk
        .map(|disk| format!("{},source={}", disk.name, disk.source));
    let mut arguments = vec![
        "copy",
        &order.source_name,
        &target,
        "--refresh",
        "--mode=push",
        "--device",
        &clear,
        "--device",
        &acl,
        "--project",
        &order.source_project,
        "--target-project",
        &dest.project,
    ];
    if let Some(device) = &disk {
        arguments.extend(["--device", device]);
    }
    if run(stage.path(), 1200, &arguments)?.status.success() {
        return Ok(1);
    }
    Err(failed("Incus could not refresh the remote instance"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &str = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";

    #[test]
    fn exactly_one_public_certificate_is_admitted() {
        assert!(exact_pem(CERT));
        assert!(!exact_pem(&format!("{CERT}{CERT}")));
        assert!(!exact_pem(&CERT.replace("CERTIFICATE", "PRIVATE KEY")));
    }

    #[test]
    fn positional_resource_names_cannot_be_options_or_other_remotes() {
        let order = |target| {
            json!({
                "destination": {
                    "remote": "test-remote",
                    "address": "192.0.2.1:8444",
                    "certificate": CERT,
                    "client_config": "/unused",
                    "project": "test"
                },
                "source_project": "test",
                "source_pool": "test",
                "source_name": "source",
                "target_pool": "test",
                "target_name": target
            })
        };
        for target in ["--mode=pull", "other:volume", "pool/volume"] {
            assert_eq!(
                volume_push(&order(target)).unwrap_err().code,
                "incus.input_invalid"
            );
        }
    }
}
