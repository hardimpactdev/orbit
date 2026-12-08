//! Reverb's Docker container and private upstream for the node's Caddy.

use std::{collections::HashMap, path::Path};

use bollard::{
    Docker,
    container::{
        Config, CreateContainerOptions, InspectContainerOptions, RemoveContainerOptions,
        StartContainerOptions,
    },
    errors::Error,
    image::CreateImageOptions,
    models::{HostConfig, Mount, MountTypeEnum, PortBinding, RestartPolicy, RestartPolicyNameEnum},
};
use futures::TryStreamExt as _;

use super::{Owned, Settings, Step, caddy};

const CADDY_DROPIN: &str = include_str!("../../../../../node/systemd/caddy-websocket.conf");
const APPS_MOUNT: &str = "/etc/orbit-reverb";
const OWNER: &str = "orbit.websocket";
const PORT: &str = "8080/tcp";

/// The parent directory must be mounted so Reverb sees each atomic file replacement.
pub fn apps_dir(s: &Settings) -> String {
    format!("{}/reverb", s.lib())
}

fn name(s: &Settings) -> String {
    format!("{}-websocket", s.prefix)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub name: String,
    pub directory: String,
    pub port: u16,
    pub image: String,
}

fn image() -> String {
    std::env::var("ORBIT_REVERB_IMAGE").unwrap_or_else(|_| super::pins::REVERB_IMAGE.into())
}

pub fn install(s: &Settings) -> Vec<Step> {
    let server = caddy::server(s);
    let mut steps = caddy::install(s);
    let dropin = server.dropin(&name(s));
    steps.extend([
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload_when: vec![],
        },
        Step::Dir(Owned::root(apps_dir(s), 0o700)),
        Step::DropIn {
            owned: Owned::root(dropin, 0o644),
            content: CADDY_DROPIN.into(),
        },
        Step::ReverbContainer(Container {
            name: name(s),
            directory: apps_dir(s),
            port: s.websocket_port,
            image: image(),
        }),
        Step::WaitHttp {
            url: format!("http://127.0.0.1:{}/", s.websocket_port),
            secs: 60,
        },
    ]);
    steps
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::Caddy(caddy::Change::RemoveWebsocket(caddy::Target::of(s))),
        Step::RemoveReverb(name(s)),
        Step::Remove { path: apps_dir(s) },
        Step::Remove {
            path: caddy::server(s).dropin(&name(s)),
        },
    ]
}

fn docker() -> Result<Docker, Error> {
    Docker::connect_with_unix_defaults()
}

async fn inspect(
    docker: &Docker,
    name: &str,
) -> Result<Option<bollard::models::ContainerInspectResponse>, Error> {
    match docker
        .inspect_container(name, None::<InspectContainerOptions>)
        .await
    {
        Ok(info) => Ok(Some(info)),
        Err(Error::DockerResponseServerError {
            status_code: 404, ..
        }) => Ok(None),
        Err(err) => Err(err),
    }
}

fn owns(info: &bollard::models::ContainerInspectResponse) -> bool {
    info.config
        .as_ref()
        .and_then(|config| config.labels.as_ref())
        .and_then(|labels| labels.get(OWNER))
        .is_some_and(|owner| owner == "true")
}

fn matches(info: &bollard::models::ContainerInspectResponse, wanted: &Container) -> bool {
    let Some(config) = &info.config else {
        return false;
    };
    let Some(host) = &info.host_config else {
        return false;
    };
    owns(info)
        && config.image.as_deref() == Some(&wanted.image)
        && host.mounts.as_ref().is_some_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.source.as_deref() == Some(&wanted.directory)
                    && mount.target.as_deref() == Some(APPS_MOUNT)
                    && mount.read_only == Some(true)
            })
        })
        && host
            .port_bindings
            .as_ref()
            .and_then(|ports| ports.get(PORT))
            .and_then(Option::as_ref)
            .is_some_and(|ports| {
                ports.iter().any(|port| {
                    port.host_ip.as_deref() == Some("127.0.0.1")
                        && port.host_port.as_deref() == Some(&wanted.port.to_string())
                })
            })
}

fn running(info: &bollard::models::ContainerInspectResponse) -> bool {
    info.state
        .as_ref()
        .and_then(|state| state.running)
        .unwrap_or_default()
}

pub fn in_place(wanted: &Container) -> bool {
    crate::caddy::block_on(async {
        let docker = docker()?;
        inspect(&docker, &wanted.name)
            .await
            .map(|info| info.is_some_and(|info| matches(&info, wanted) && running(&info)))
    })
    .ok()
    .and_then(Result::ok)
    .unwrap_or_default()
}

pub fn converge(wanted: &Container) -> Result<bool, String> {
    crate::caddy::block_on(async {
        anyhow::ensure!(
            wanted.image.starts_with("sha256:") || wanted.image.contains("@sha256:"),
            "Reverb image must be pinned by digest"
        );
        let docker = docker()?;
        let existing = inspect(&docker, &wanted.name).await?;
        if let Some(info) = &existing {
            anyhow::ensure!(owns(info), "Reverb container name is already in use");
            if matches(info, wanted) {
                if running(info) {
                    return Ok(false);
                }
                docker
                    .start_container(&wanted.name, None::<StartContainerOptions<String>>)
                    .await?;
                return Ok(true);
            }
        }
        match docker.inspect_image(&wanted.image).await {
            Ok(_) => {}
            Err(Error::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                docker
                    .create_image(
                        Some(CreateImageOptions {
                            from_image: wanted.image.as_str(),
                            ..Default::default()
                        }),
                        None,
                        None,
                    )
                    .try_for_each(|_| async { Ok(()) })
                    .await?;
            }
            Err(err) => return Err(err.into()),
        }
        if existing.is_some() {
            remove_owned(&docker, &wanted.name).await?;
        }
        docker
            .create_container(
                Some(CreateContainerOptions {
                    name: wanted.name.as_str(),
                    platform: None,
                }),
                Config {
                    image: Some(wanted.image.clone()),
                    labels: Some(HashMap::from([(OWNER.to_owned(), "true".into())])),
                    host_config: Some(HostConfig {
                        mounts: Some(vec![Mount {
                            typ: Some(MountTypeEnum::BIND),
                            source: Some(wanted.directory.clone()),
                            target: Some(APPS_MOUNT.into()),
                            read_only: Some(true),
                            ..Default::default()
                        }]),
                        port_bindings: Some(HashMap::from([(
                            PORT.into(),
                            Some(vec![PortBinding {
                                host_ip: Some("127.0.0.1".into()),
                                host_port: Some(wanted.port.to_string()),
                            }]),
                        )])),
                        restart_policy: Some(RestartPolicy {
                            name: Some(RestartPolicyNameEnum::UNLESS_STOPPED),
                            maximum_retry_count: None,
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await?;
        docker
            .start_container(&wanted.name, None::<StartContainerOptions<String>>)
            .await?;
        Ok(true)
    })?
    .map_err(|err: anyhow::Error| err.to_string())
}

async fn remove_owned(docker: &Docker, name: &str) -> anyhow::Result<bool> {
    let Some(info) = inspect(docker, name).await? else {
        return Ok(false);
    };
    anyhow::ensure!(owns(&info), "Reverb container name is already in use");
    let id = info
        .id
        .ok_or_else(|| anyhow::anyhow!("Docker returned no Reverb container ID"))?;
    docker
        .remove_container(
            &id,
            Some(RemoveContainerOptions {
                force: true,
                ..Default::default()
            }),
        )
        .await?;
    Ok(true)
}

pub fn remove(name: &str) -> Result<bool, String> {
    if !Path::new("/var/run/docker.sock").exists() {
        return Ok(false);
    }
    crate::caddy::block_on(async { remove_owned(&docker()?, name).await })?
        .map_err(|err| err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn role_plans_a_container_with_a_namespaced_directory_and_port() {
        let mut s = settings("orbit-test");
        s.websocket_port = 8791;
        assert!(install(&s).iter().any(|step| matches!(step, Step::ReverbContainer(c)
            if c.name == "orbit-test-websocket" && c.directory == "/var/lib/orbit-test/reverb" && c.port == 8791)));
        assert!(uninstall(&s).contains(&Step::RemoveReverb("orbit-test-websocket".into())));
    }
}
