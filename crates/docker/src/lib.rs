//! Typed Docker Engine operations over its Unix socket.

pub mod reconcile;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::net::IpAddr;
use std::time::Duration;

use bollard::Docker;
use bollard::container::{LogOutput, StartContainerResult, StopContainerResult};
use bollard::errors::Error;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::{
    ContainerCreateBody, HealthConfig, HostConfig, HostConfigCgroupnsModeEnum, HostConfigLogConfig,
    Mount as EngineMount, MountBindOptions, MountBindOptionsPropagationEnum, MountType,
    PortBinding, PortSummaryTypeEnum, RestartPolicy as EngineRestart, RestartPolicyNameEnum,
    VolumeCreateRequest,
};
use bollard::query_parameters::{
    AttachContainerOptionsBuilder, CreateContainerOptionsBuilder, CreateImageOptionsBuilder,
    DownloadFromContainerOptionsBuilder, InspectImageOptions, ListContainersOptionsBuilder,
    ListVolumesOptionsBuilder, LogsOptionsBuilder, RemoveContainerOptionsBuilder,
    RemoveVolumeOptions, RenameContainerOptionsBuilder, UploadToContainerOptionsBuilder,
    WaitContainerOptionsBuilder,
};
use bytes::Bytes;
use futures::{Stream, TryFutureExt as _, TryStreamExt as _};
use orbit_proto::docker::{HOST_ROOT, HostInspection};
use orbit_proto::firewall::audit::{Protocol, PublishedPort};
use serde::Deserialize;
use tokio::io::AsyncWriteExt as _;

/// The daemon socket used by Orbit.
pub const SOCKET: &str = "/var/run/docker.sock";

/// What a failed replacement can prove about the previous container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Previous {
    /// No verified outcome for a previous container.
    #[default]
    Unknown,
    /// It failed before touching the previous container.
    Unchanged,
    /// The previous container was restored and passed readback.
    Restored,
}

/// User-facing failures contain stable codes and omit daemon data, which may contain secrets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Failure {
    /// An error code suitable for an Operation result.
    pub code: &'static str,
    /// The HTTP status when the daemon refused a request.
    pub status: Option<u16>,
    /// Outcome of a failed replacement.
    pub previous: Previous,
}

impl Failure {
    /// Makes a failure for an Orbit-side check.
    pub const fn new(code: &'static str) -> Self {
        Self {
            code,
            status: None,
            previous: Previous::Unknown,
        }
    }
}

// The daemon's text may include mounts, environment or credentials. Only return known causes.
fn container_error(error: Error, step: &'static str) -> Failure {
    let code = if let Error::DockerResponseServerError { message, .. } = &error {
        let detail = message.to_ascii_lowercase();
        if detail.contains("cdi")
            && (detail.contains("device driver")
                || detail.contains("unresolvable")
                || detail.contains("inject"))
        {
            "docker.cdi_unavailable"
        } else if detail.contains("port is already allocated")
            || detail.contains("address already in use")
        {
            "docker.port_in_use"
        } else if detail.contains("invalid mount")
            || detail.contains("error mounting")
            || detail.contains("mount source path")
        {
            "docker.mount_invalid"
        } else {
            step
        }
    } else {
        step
    };
    Failure {
        code,
        ..Failure::from(error)
    }
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        let status = match error {
            Error::DockerResponseServerError { status_code, .. } => Some(status_code),
            _ => None,
        };
        Self {
            code: "docker.engine_failed",
            status,
            previous: Previous::Unknown,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.code)?;
        if let Some(status) = self.status {
            write!(out, " (HTTP {status})")?;
        }
        if self.code == "docker.cdi_unavailable" {
            out.write_str(": enable Docker CDI and include /etc/cdi in its spec directories")?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

type Result<T> = std::result::Result<T, Failure>;

/// A mount source is a host path or a named volume.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum MountKind {
    /// An existing host path.
    Bind,
    /// A named Docker volume.
    Volume,
}

/// A mount in a container.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Mount {
    /// The source type.
    #[serde(rename = "type")]
    pub kind: MountKind,
    /// A host path or volume name.
    pub source: String,
    /// The absolute path in the container.
    pub target: String,
    /// Whether the container can read but cannot write the mount.
    #[serde(default)]
    pub read_only: bool,
}

/// A published TCP port.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct Port {
    /// The host address to listen on.
    pub host_ip: IpAddr,
    /// The listening port on the host.
    pub host_port: u16,
    /// The target port in the container.
    pub container_port: u16,
}

/// When Docker should restart a stopped container.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub enum Restart {
    /// Leave it stopped.
    #[default]
    No,
    /// Restart even when a caller previously stopped it.
    Always,
    /// Keep a manually stopped container down after a daemon restart.
    UnlessStopped,
}

impl Restart {
    /// The Docker restart policy name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Always => "always",
            Self::UnlessStopped => "unless-stopped",
        }
    }
}

/// A container's configuration. Environment values are omitted from debug output.
#[derive(Clone, Default)]
pub struct Spec {
    /// The source image reference.
    pub image: String,
    /// A command override.
    pub command: Option<Vec<String>>,
    /// Non-secret files to install in the container before it starts.
    pub files: BTreeMap<String, String>,
    /// Use the host's network namespace instead of the Docker bridge.
    pub host_network: bool,
    /// Have no network at all.
    pub offline: bool,
    /// Read-only host filesystem and namespace access for trusted workloads.
    pub host_inspection: Option<HostInspection>,
    /// Immutable OCI policy and the CDI device that installs it before each start.
    pub process_egress: Option<(String, Vec<orbit_proto::docker::EgressGrant>)>,
    /// An entrypoint override.
    pub entrypoint: Option<Vec<String>>,
    /// A working-directory override.
    pub working_dir: Option<String>,
    /// Environment entries in Docker's KEY=value form.
    pub environment: Vec<String>,
    /// Container metadata, including the caller's ownership labels.
    pub labels: BTreeMap<String, String>,
    /// Host binds and named volumes.
    pub mounts: Vec<Mount>,
    /// Published ports.
    pub ports: Vec<Port>,
    /// Restart policy.
    pub restart: Restart,
    /// Override for Docker's own `HEALTHCHECK` test command (`CMD`), inheriting image timing.
    pub healthcheck_command: Option<Vec<String>>,
}

impl fmt::Debug for Spec {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("Spec")
            .field("image", &self.image)
            .field("labels", &self.labels)
            .field("restart", &self.restart)
            .finish_non_exhaustive()
    }
}

/// The container identity and configuration fields needed by its owner.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ContainerMeta {
    /// The daemon-assigned ID.
    pub id: String,
    /// The image reference supplied when the container was created.
    pub image: String,
    /// Docker's container state.
    pub status: String,
    /// The most recent start timestamp.
    pub started_at: String,
    /// The image's configured health check status, when present.
    pub health: Option<String>,
    /// Labels written on creation.
    pub labels: BTreeMap<String, String>,
    /// Docker's pinned network namespace path and immutable Process policy, when confined.
    pub process_network: Option<(String, String)>,
    /// Bind mounts and named volumes from the container configuration.
    pub mounts: Vec<Mount>,
    /// TCP port bindings from the container configuration.
    pub ports: Vec<Port>,
    /// Environment variable names. Values are intentionally discarded.
    pub env_names: Vec<String>,
}

/// How a container runs or ended, and nothing of how it is configured.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ContainerRun {
    /// The daemon-assigned ID.
    pub id: String,
    /// The container's own name.
    pub name: String,
    /// Docker's container state.
    pub status: String,
    /// The most recent start timestamp.
    pub started_at: String,
    /// When it ended last.
    pub finished_at: String,
    /// How it ended last.
    pub exit_code: i64,
    /// How often its restart policy started it again since it was last started on request.
    pub restarts: u64,
}

/// Options for a bounded tail or live follow.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Logs {
    /// The last number of lines.
    Tail(usize),
    /// Follow from a Unix timestamp.
    Follow(i64),
}

/// One Docker log frame.
#[derive(Clone, Debug)]
pub struct LogFrame {
    /// True for stderr, false for stdout or a TTY.
    pub stderr: bool,
    /// Unprocessed bytes, including any Docker timestamp.
    pub message: Bytes,
}

/// An asynchronous Docker Engine client.
#[derive(Clone, Debug)]
pub struct Client(Docker, Duration);

fn optional<T>(result: std::result::Result<T, Error>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// A container's own name among those listed for it; the others are its links in other containers.
fn canonical_name(names: Option<Vec<String>>) -> Option<String> {
    names?.into_iter().find_map(|name| {
        let name = name.trim_start_matches('/');
        (!name.contains('/')).then(|| name.to_owned())
    })
}

impl Client {
    /// Connects to the daemon at a Unix socket with a request timeout.
    ///
    /// # Errors
    /// Returns an error when the socket configuration is invalid.
    pub fn new(socket: &str, timeout: Duration) -> Result<Self> {
        Ok(Self(
            Docker::connect_with_unix(
                socket,
                timeout.as_secs(),
                &bollard::ClientVersion {
                    major_version: 1,
                    minor_version: 44,
                },
            )?,
            timeout,
        ))
    }

    /// Checks whether the Docker Engine answers on this client's Unix socket.
    pub async fn reachable(&self) -> bool {
        self.0.ping().await.is_ok()
    }

    /// Require the daemon to read CDI specifications from the directory Orbit manages.
    ///
    /// # Errors
    /// The daemon is unreachable or does not advertise this CDI directory.
    pub async fn require_cdi(&self, directory: &std::path::Path) -> Result<()> {
        let dirs = self.0.info().await?.cdi_spec_dirs.unwrap_or_default();
        if dirs
            .iter()
            .any(|dir| std::path::Path::new(dir) == directory)
        {
            Ok(())
        } else {
            Err(Failure::new("docker.cdi_unavailable"))
        }
    }

    /// Pulls a reference if absent.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot inspect or pull the image.
    pub async fn ensure_image(&self, reference: &str) -> Result<()> {
        if optional(
            self.0
                .inspect_image(reference, None::<InspectImageOptions>)
                .await,
        )?
        .is_none()
        {
            self.0
                .create_image(
                    Some(
                        CreateImageOptionsBuilder::default()
                            .from_image(reference)
                            .build(),
                    ),
                    None,
                    None,
                )
                .try_for_each(|_| async { Ok(()) })
                .await?;
        }
        Ok(())
    }

    /// Reads the container, if present.
    ///
    /// # Errors
    /// Returns an error when the daemon request fails or the identity is missing.
    pub async fn inspect(&self, name: &str) -> Result<Option<ContainerMeta>> {
        let Some(found) = optional(self.0.inspect_container(name, None).await)? else {
            return Ok(None);
        };
        let config = found.config.unwrap_or_default();
        let state = found.state.unwrap_or_default();
        let host = found.host_config.unwrap_or_default();
        let mounts = host
            .mounts
            .unwrap_or_default()
            .into_iter()
            .filter_map(|mount| {
                let kind = match mount.typ? {
                    MountType::BIND => MountKind::Bind,
                    MountType::VOLUME => MountKind::Volume,
                    _ => return None,
                };
                Some(Mount {
                    kind,
                    source: mount.source?,
                    target: mount.target?,
                    read_only: mount.read_only.unwrap_or_default(),
                })
            })
            .collect();
        let mut ports = Vec::new();
        for (port, bindings) in host.port_bindings.unwrap_or_default() {
            if let Some(container_port) =
                port.strip_suffix("/tcp").and_then(|port| port.parse().ok())
            {
                ports.extend(bindings.into_iter().flatten().filter_map(|binding| {
                    Some(Port {
                        container_port,
                        host_ip: binding.host_ip?.parse().ok()?,
                        host_port: binding.host_port?.parse().ok()?,
                    })
                }));
            }
        }
        Ok(Some(ContainerMeta {
            id: found
                .id
                .filter(|id| !id.is_empty())
                .ok_or(Failure::new("docker.identity_missing"))?,
            image: config.image.unwrap_or_default(),
            status: state
                .status
                .map_or_else(String::new, |status| status.to_string()),
            started_at: state.started_at.unwrap_or_default(),
            health: state
                .health
                .and_then(|health| health.status)
                .map(|status| status.to_string()),
            labels: config.labels.unwrap_or_default().into_iter().collect(),
            process_network: host
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.get(orbit_proto::docker::EGRESS_ANNOTATION))
                .map(|policy| {
                    (
                        found
                            .network_settings
                            .and_then(|net| net.sandbox_key)
                            .unwrap_or_default(),
                        policy.clone(),
                    )
                }),
            mounts,
            ports,
            env_names: config
                .env
                .unwrap_or_default()
                .iter()
                .map(|entry| entry.split('=').next().unwrap_or_default().to_owned())
                .collect(),
        }))
    }

    /// Creates a stopped container and returns its immutable ID.
    ///
    /// # Errors
    /// Returns an error for an invalid spec, a name conflict, or a daemon failure.
    pub async fn create(&self, name: &str, spec: Spec) -> Result<String> {
        self.create_with(name, spec, None).await
    }

    async fn create_with(
        &self,
        name: &str,
        mut spec: Spec,
        init_dir: Option<&str>,
    ) -> Result<String> {
        let files = std::mem::take(&mut spec.files);
        let archive = if files.is_empty() {
            None
        } else {
            Some(config_archive(&files).map_err(|_| Failure::new("docker.input_invalid"))?)
        };
        let mut body = create_body(spec)?;
        if let Some(dir) = init_dir {
            let host = body.host_config.get_or_insert_with(HostConfig::default);
            host.auto_remove = Some(true);
            host.network_mode = Some("none".into());
            host.tmpfs = Some(HashMap::from([(
                dir.into(),
                "mode=0700,noexec,nosuid,nodev".into(),
            )]));
            host.log_config = Some(HostConfigLogConfig {
                typ: Some("none".into()),
                config: None,
            });
            body.attach_stdin = Some(true);
            body.attach_stdout = Some(true);
            body.attach_stderr = Some(true);
            body.open_stdin = Some(true);
            body.stdin_once = Some(true);
        }
        let id = self
            .0
            .create_container(
                Some(CreateContainerOptionsBuilder::default().name(name).build()),
                body,
            )
            .await
            .map_err(|e| container_error(e, "docker.create_failed"))?
            .id;
        if let Some(archive) = archive
            && let Err(error) = self
                .0
                .upload_to_container(
                    &id,
                    Some(UploadToContainerOptionsBuilder::default().path("/").build()),
                    bollard::body_full(Bytes::from(archive)),
                )
                .await
        {
            self.remove_id(&id).await?;
            return Err(error.into());
        }
        Ok(id)
    }

    /// Starts a container by ID or name. Reports whether it was started.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot start the container.
    pub async fn start(&self, container: &str) -> Result<bool> {
        Ok(self
            .0
            .start_container(container, None)
            .await
            .map_err(|e| container_error(e, "docker.start_failed"))?
            == StartContainerResult::Started)
    }

    /// Stops a container by ID or name. Reports whether it was stopped.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot stop the container.
    pub async fn stop(&self, container: &str) -> Result<bool> {
        Ok(self.0.stop_container(container, None).await? == StopContainerResult::Stopped)
    }

    /// Restarts a container by ID or name.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot restart the container.
    pub async fn restart(&self, container: &str) -> Result<()> {
        self.0
            .restart_container(container, None)
            .await
            .map_err(|e| container_error(e, "docker.restart_failed"))
    }

    /// Moves a container to a different name.
    ///
    /// # Errors
    /// Returns an error when the name is taken or the container cannot be renamed.
    pub async fn rename(&self, id: &str, name: &str) -> Result<()> {
        Ok(self
            .0
            .rename_container(
                id,
                RenameContainerOptionsBuilder::default().name(name).build(),
            )
            .await?)
    }

    /// Removes the inspected container by immutable ID and keeps all volumes.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot remove the container.
    pub async fn remove(&self, container: &ContainerMeta) -> Result<bool> {
        self.remove_id(&container.id).await
    }

    /// Removes a container by immutable ID and keeps all volumes.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot remove the container.
    pub async fn remove_id(&self, id: &str) -> Result<bool> {
        if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Failure::new("docker.identity_missing"));
        }
        Ok(optional(
            self.0
                .remove_container(
                    id,
                    Some(RemoveContainerOptionsBuilder::default().force(true).build()),
                )
                .await,
        )?
        .is_some())
    }

    /// Lists canonical container names with the requested labels.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot list containers.
    pub async fn containers(&self, labels: &BTreeMap<String, String>) -> Result<Vec<String>> {
        let containers = self
            .0
            .list_containers(Some(
                ListContainersOptionsBuilder::default()
                    .all(true)
                    .filters(&label_filter(labels))
                    .build(),
            ))
            .await?;
        Ok(containers
            .into_iter()
            .filter_map(|listed| canonical_name(listed.names))
            .collect())
    }

    /// How the containers with the requested labels run, of those whose name `wanted` takes. One that goes meanwhile is left
    /// out.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot list or inspect the containers.
    pub async fn runs(
        &self,
        labels: &BTreeMap<String, String>,
        wanted: impl Fn(&str) -> bool,
    ) -> Result<Vec<ContainerRun>> {
        let mut runs = Vec::new();
        for name in self.containers(labels).await? {
            if !wanted(&name) {
                continue;
            }
            let Some(found) = optional(self.0.inspect_container(&name, None).await)? else {
                continue;
            };
            let state = found.state.unwrap_or_default();
            runs.push(ContainerRun {
                id: found.id.unwrap_or_default(),
                name,
                status: state
                    .status
                    .map_or_else(String::new, |status| status.to_string()),
                started_at: state.started_at.unwrap_or_default(),
                finished_at: state.finished_at.unwrap_or_default(),
                exit_code: state.exit_code.unwrap_or_default(),
                restarts: found
                    .restart_count
                    .and_then(|count| count.try_into().ok())
                    .unwrap_or_default(),
            });
        }
        Ok(runs)
    }

    /// The TCP and UDP ports that running containers publish on the host now, as `docker ps` shows them.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot list containers, or lists a container without a name or a published port
    /// without its address.
    pub async fn published(&self) -> Result<Vec<PublishedPort>> {
        let running = ListContainersOptionsBuilder::default().all(false).build();
        let mut out = Vec::new();
        for container in self.0.list_containers(Some(running)).await? {
            let name =
                canonical_name(container.names).ok_or(Failure::new("docker.identity_missing"))?;
            let image = container.image.unwrap_or_default();
            for port in container.ports.unwrap_or_default() {
                let protocol = match port.typ {
                    Some(PortSummaryTypeEnum::TCP) => Protocol::Tcp,
                    Some(PortSummaryTypeEnum::UDP) => Protocol::Udp,
                    _ => continue,
                };
                // An exposed port that nobody published has no host port.
                let Some(host_port) = port.public_port else {
                    continue;
                };
                out.push(PublishedPort {
                    name: name.clone(),
                    image: image.clone(),
                    host_address: port
                        .ip
                        .and_then(|ip| ip.parse().ok())
                        .ok_or(Failure::new("docker.binding_invalid"))?,
                    host_port,
                    container_port: port.private_port,
                    protocol,
                });
            }
        }
        Ok(out)
    }

    /// Creates a named volume or verifies that the existing volume carries its owner's labels.
    ///
    /// # Errors
    /// Returns an error when the name is owned by someone else or the daemon fails.
    pub async fn ensure_volume(&self, name: &str, labels: &BTreeMap<String, String>) -> Result<()> {
        let volume = match optional(self.0.inspect_volume(name).await)? {
            Some(volume) => volume,
            None => {
                self.0
                    .create_volume(VolumeCreateRequest {
                        name: Some(name.into()),
                        labels: Some(labels.clone().into_iter().collect()),
                        ..Default::default()
                    })
                    .await?
            }
        };
        if !labels
            .iter()
            .all(|(key, value)| volume.labels.get(key) == Some(value))
        {
            return Err(Failure::new("docker.volume_not_owned"));
        }
        Ok(())
    }

    /// The labels of a named volume, or `None` when no volume has the name.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot inspect volumes.
    pub async fn volume_labels(&self, name: &str) -> Result<Option<BTreeMap<String, String>>> {
        Ok(optional(self.0.inspect_volume(name).await)?
            .map(|volume| volume.labels.into_iter().collect()))
    }

    /// Lists named volumes with the requested labels.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot list volumes.
    pub async fn volumes(&self, labels: &BTreeMap<String, String>) -> Result<Vec<String>> {
        let found = self
            .0
            .list_volumes(Some(
                ListVolumesOptionsBuilder::default()
                    .filters(&label_filter(labels))
                    .build(),
            ))
            .await?;
        Ok(found
            .volumes
            .unwrap_or_default()
            .into_iter()
            .map(|volume| volume.name)
            .collect())
    }

    /// Removes a volume. Docker refuses while a container references it.
    ///
    /// # Errors
    /// Returns an error when the daemon cannot remove the volume.
    pub async fn remove_volume(&self, name: &str) -> Result<bool> {
        Ok(optional(
            self.0
                .remove_volume(name, None::<RemoveVolumeOptions>)
                .await,
        )?
        .is_some())
    }

    /// Streams a tar archive of `path` in a container, running or stopped. The archive's entries are named from the
    /// path's last component, and a volume mounted at `path` is read from the volume itself.
    pub fn archive(&self, container: &str, path: &str) -> impl Stream<Item = Result<Bytes>> + '_ {
        self.0
            .download_from_container(
                container,
                Some(
                    DownloadFromContainerOptionsBuilder::default()
                        .path(path)
                        .build(),
                ),
            )
            .map_err(|e| container_error(e, "docker.archive_failed"))
    }

    /// Extracts a tar archive under the directory `path` of a created container, keeping each entry's owner and mode
    /// as the archive records them. A volume mounted below `path` receives the entries under its mount point.
    ///
    /// # Errors
    /// Returns an error when the archive cannot be read or the daemon refuses it.
    pub async fn extract(
        &self,
        container: &str,
        path: &str,
        tar: impl Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static,
    ) -> Result<()> {
        self.0
            .upload_to_container(
                container,
                Some(
                    UploadToContainerOptionsBuilder::default()
                        .path(path)
                        .build(),
                ),
                bollard::body_try_stream(tar.map_ok(Bytes::from)),
            )
            .await
            .map_err(|e| container_error(e, "docker.extract_failed"))
    }

    /// Runs a command with optional stdin. Only the exit result is returned.
    ///
    /// # Errors
    /// Returns an error when the command fails or its exit status is unavailable.
    pub async fn exec(
        &self,
        container: &str,
        user: Option<&str>,
        command: &[String],
        stdin: &[u8],
    ) -> Result<()> {
        let exec = self
            .0
            .create_exec(
                container,
                CreateExecOptions {
                    cmd: Some(command.to_vec()),
                    user: user.map(str::to_owned),
                    attach_stdin: Some(!stdin.is_empty()),
                    attach_stdout: Some(true),
                    attach_stderr: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        let StartExecResults::Attached { input, output } =
            self.0.start_exec(&exec.id, None).await?
        else {
            return Err(Failure::new("docker.exec_detached"));
        };
        tokio::try_join!(
            send_input(input, stdin),
            output
                .try_for_each(|_| async { Ok(()) })
                .map_err(Failure::from)
        )?;
        if self.0.inspect_exec(&exec.id).await?.exit_code == Some(0) {
            Ok(())
        } else {
            Err(Failure::new("docker.exec_failed"))
        }
    }

    /// Runs `command` once in a container of its own with the image and files of `spec`, without a network, ports or the volumes
    /// of `spec`. Whatever happens, the container goes, and the volumes its image makes for it.
    ///
    /// # Errors
    /// Returns `docker.check_failed` when the command does not exit with 0, or a daemon failure.
    pub async fn check(&self, name: &str, spec: &Spec, command: &[String]) -> Result<()> {
        let (program, arguments) = command
            .split_first()
            .ok_or(Failure::new("docker.input_invalid"))?;
        let once = Spec {
            image: spec.image.clone(),
            files: spec.files.clone(),
            labels: spec.labels.clone(),
            entrypoint: Some(vec![program.clone()]),
            command: Some(arguments.to_vec()),
            offline: true,
            ..Spec::default()
        };
        let id = self.create(name, once).await?;
        let run = async {
            self.start(&id).await?;
            let mut exit = std::pin::pin!(
                self.0
                    .wait_container(&id, None::<bollard::query_parameters::WaitContainerOptions>)
            );
            match exit.try_next().await {
                Ok(Some(exit)) if exit.status_code == 0 => Ok(()),
                Ok(_) | Err(Error::DockerContainerWaitError { .. }) => {
                    Err(Failure::new("docker.check_failed"))
                }
                Err(error) => Err(error.into()),
            }
        };
        let result = tokio::time::timeout(self.1, run)
            .await
            .unwrap_or(Err(Failure::new("docker.timeout")));
        let removal = RemoveContainerOptionsBuilder::default()
            .force(true)
            .v(true)
            .build();
        optional(self.0.remove_container(&id, Some(removal)).await)?;
        result
    }

    /// Runs an auto-removed, network-isolated container with a private tmpfs and secret stdin.
    /// The command prints the supplied completion line after it has shut down cleanly.
    ///
    /// # Errors
    /// Returns an error when startup fails or the container exits without the completion line.
    pub async fn initialize(
        &self,
        name: &str,
        spec: Spec,
        tmpfs: &str,
        secret: &[u8],
        completion: &str,
    ) -> Result<()> {
        let id = self.create_with(name, spec, Some(tmpfs)).await?;
        let initialize = async {
            let attached = self
                .0
                .attach_container(
                    &id,
                    Some(
                        AttachContainerOptionsBuilder::default()
                            .stream(true)
                            .stdin(true)
                            .stdout(true)
                            .stderr(true)
                            .build(),
                    ),
                )
                .await?;
            self.start(&id).await?;
            let marker = async {
                let mut output = attached.output;
                let mut found = false;
                while let Some(frame) = output.try_next().await? {
                    if let LogOutput::StdOut { message } = frame {
                        found |= message.as_ref() == completion.as_bytes();
                    }
                }
                if found {
                    Ok(())
                } else {
                    Err(Failure::new("docker.init_failed"))
                }
            };
            tokio::try_join!(send_input(attached.input, secret), marker)?;
            let wait = self.0.wait_container(
                &id,
                Some(
                    WaitContainerOptionsBuilder::default()
                        .condition("removed")
                        .build(),
                ),
            );
            futures::pin_mut!(wait);
            optional(wait.try_next().await)?;
            Ok(())
        };
        let result = tokio::time::timeout(self.1, initialize)
            .await
            .unwrap_or(Err(Failure::new("docker.timeout")));
        if result.is_err() {
            let _ = self.remove_id(&id).await;
        }
        result
    }

    /// Streams timestamped stdout and stderr.
    pub fn logs(&self, container: &str, mode: Logs) -> impl Stream<Item = Result<LogFrame>> + '_ {
        let query = LogsOptionsBuilder::default()
            .stdout(true)
            .stderr(true)
            .timestamps(true);
        let query = match mode {
            Logs::Tail(lines) => query.tail(&lines.to_string()),
            Logs::Follow(since) => query
                .follow(true)
                .since(i32::try_from(since).unwrap_or(i32::MAX)),
        };
        self.0
            .logs(container, Some(query.build()))
            .map_ok(|frame| LogFrame {
                stderr: matches!(frame, LogOutput::StdErr { .. }),
                message: frame.into_bytes(),
            })
            .map_err(Failure::from)
    }
}

async fn send_input(mut input: impl tokio::io::AsyncWrite + Unpin, bytes: &[u8]) -> Result<()> {
    if !bytes.is_empty() {
        input
            .write_all(bytes)
            .await
            .map_err(|_| Failure::new("docker.stdin_failed"))?;
        input
            .shutdown()
            .await
            .map_err(|_| Failure::new("docker.stdin_failed"))?;
    }
    Ok(())
}

fn label_filter(labels: &BTreeMap<String, String>) -> HashMap<String, Vec<String>> {
    HashMap::from([(
        "label".into(),
        labels
            .iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect(),
    )])
}

fn config_archive(files: &BTreeMap<String, String>) -> std::io::Result<Vec<u8>> {
    let mut archive = tar::Builder::new(Vec::new());
    for (path, contents) in files {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(u64::try_from(contents.len()).map_err(std::io::Error::other)?);
        archive.append_data(
            &mut header,
            path.trim_start_matches('/'),
            contents.as_bytes(),
        )?;
    }
    archive.into_inner()
}

fn create_body(spec: Spec) -> Result<ContainerCreateBody> {
    let mut ports: HashMap<String, Option<Vec<PortBinding>>> = HashMap::new();
    for port in spec.ports {
        if port.host_port == 0 || port.container_port == 0 {
            return Err(Failure::new("docker.input_invalid"));
        }
        ports
            .entry(format!("{}/tcp", port.container_port))
            .or_insert_with(|| Some(Vec::new()))
            .get_or_insert_with(Vec::new)
            .push(PortBinding {
                host_ip: Some(port.host_ip.to_string()),
                host_port: Some(port.host_port.to_string()),
            });
    }
    let mut targets = BTreeSet::new();
    let mut mounts = spec
        .mounts
        .into_iter()
        .map(|mount| {
            let (valid, typ) = match mount.kind {
                MountKind::Bind => (
                    orbit_proto::docker::path_ok(&mount.source)
                        && std::fs::symlink_metadata(&mount.source).is_ok(),
                    MountType::BIND,
                ),
                MountKind::Volume => (
                    orbit_proto::docker::name_ok(&mount.source),
                    MountType::VOLUME,
                ),
            };
            if !valid
                || !orbit_proto::docker::path_ok(&mount.target)
                || !targets.insert(mount.target.clone())
            {
                return Err(Failure::new("docker.mount_invalid"));
            }
            Ok(EngineMount {
                typ: Some(typ),
                source: Some(mount.source),
                target: Some(mount.target),
                read_only: Some(mount.read_only),
                ..Default::default()
            })
        })
        .collect::<Result<Vec<_>>>()?;
    if spec.host_inspection.is_some() {
        if !targets.insert(HOST_ROOT.into()) {
            return Err(Failure::new("docker.mount_invalid"));
        }
        mounts.push(EngineMount {
            typ: Some(MountType::BIND),
            source: Some("/".into()),
            target: Some(HOST_ROOT.into()),
            read_only: Some(true),
            bind_options: Some(MountBindOptions {
                propagation: Some(MountBindOptionsPropagationEnum::RSLAVE),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    let restart = match spec.restart {
        Restart::No => RestartPolicyNameEnum::NO,
        Restart::Always => RestartPolicyNameEnum::ALWAYS,
        Restart::UnlessStopped => RestartPolicyNameEnum::UNLESS_STOPPED,
    };
    let mut confined = HostConfig::default();
    if let Some((device, grants)) = spec.process_egress {
        use orbit_proto::docker::{EGRESS_ANNOTATION, EgressDestination, EgressProtocol};
        if spec.host_network
            || spec.host_inspection.is_some()
            || !orbit_proto::docker::valid_egress(&grants)
        {
            return Err(Failure::new("docker.input_invalid"));
        }
        let resolvers: BTreeSet<_> = grants
            .iter()
            .filter_map(|g| match g.destination {
                EgressDestination::Address(ip)
                    if g.port.get() == 53 && g.protocol == EgressProtocol::Udp =>
                {
                    Some(ip.to_string())
                }
                _ => None,
            })
            .collect();
        if !resolvers.is_empty() {
            confined.dns = Some(resolvers.into_iter().collect());
        }
        confined.cap_drop = Some(vec!["NET_RAW".into(), "NET_ADMIN".into()]);
        confined.annotations = Some(HashMap::from([(
            EGRESS_ANNOTATION.into(),
            serde_json::to_string(&grants).map_err(|_| Failure::new("docker.input_invalid"))?,
        )]));
        confined.device_requests = Some(vec![bollard::models::DeviceRequest {
            driver: Some("cdi".into()),
            device_ids: Some(vec![device]),
            ..Default::default()
        }]);
    }
    let healthcheck = match spec.healthcheck_command {
        None => None,
        Some(command) => {
            if !orbit_proto::health_check::valid_command(&command) {
                return Err(Failure::new("docker.input_invalid"));
            }
            let mut test = Vec::with_capacity(command.len() + 1);
            test.push("CMD".into());
            test.extend(command);
            Some(HealthConfig {
                test: Some(test),
                ..Default::default()
            })
        }
    };
    Ok(ContainerCreateBody {
        image: Some(spec.image),
        cmd: spec.command,
        entrypoint: spec.entrypoint,
        working_dir: spec.working_dir,
        env: Some(spec.environment),
        labels: Some(spec.labels.into_iter().collect()),
        exposed_ports: Some(ports.keys().cloned().collect()),
        healthcheck,
        host_config: Some(HostConfig {
            mounts: Some(mounts),
            port_bindings: Some(ports),
            network_mode: match (spec.offline, spec.host_network) {
                (true, _) => Some("none".into()),
                (false, true) => Some("host".into()),
                (false, false) => None,
            },
            pid_mode: (spec.host_inspection == Some(HostInspection::Filesystem))
                .then(|| "host".into()),
            cgroupns_mode: (spec.host_inspection == Some(HostInspection::Cgroups))
                .then_some(HostConfigCgroupnsModeEnum::HOST),
            restart_policy: Some(EngineRestart {
                name: Some(restart),
                maximum_retry_count: None,
            }),
            ..confined
        }),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests;
