//! Reverb's Docker container and private upstream for the node's Caddy.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use orbit_docker::{Client, ContainerMeta, Failure, Mount, MountKind, Port, Restart, Spec};

use crate::executor::docker;

use super::{Owned, Settings, Step, caddy};

const CADDY_DROPIN: &str = include_str!("../../../../../node/systemd/caddy-websocket.conf");
const APPS_MOUNT: &str = "/etc/orbit-reverb";
const OWNER: &str = "orbit.websocket";
const PORT: u16 = 8080;

/// The parent directory must be mounted so Reverb sees each atomic file replacement.
pub fn apps_dir(s: &Settings) -> String {
    format!("{}/reverb", s.lib())
}

fn boot_cleanup(s: &Settings) -> String {
    format!("/etc/tmpfiles.d/{}-reverb.conf", s.prefix)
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
        // Docker can start before the agent. Remove the previous boot's credentials
        // during systemd-tmpfiles setup so Reverb starts with an empty provider.
        Step::File {
            owned: Owned::root(boot_cleanup(s), 0o644),
            content: format!("r! {}/apps.json - - - - -\n", apps_dir(s)),
            check: None,
        },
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
        Step::Remove {
            path: boot_cleanup(s),
        },
        Step::Remove { path: apps_dir(s) },
        Step::Remove {
            path: caddy::server(s).dropin(&name(s)),
        },
    ]
}

fn owns(info: &ContainerMeta) -> bool {
    info.labels.get(OWNER).is_some_and(|owner| owner == "true")
}

impl Container {
    fn mount(&self) -> Mount {
        Mount {
            kind: MountKind::Bind,
            source: self.directory.clone(),
            target: APPS_MOUNT.into(),
            read_only: true,
        }
    }

    fn binding(&self) -> Port {
        Port {
            host_ip: Ipv4Addr::LOCALHOST.into(),
            host_port: self.port,
            container_port: PORT,
        }
    }

    fn matches(&self, info: &ContainerMeta) -> bool {
        owns(info)
            && info.image == self.image
            && info.mounts.contains(&self.mount())
            && info.ports.contains(&self.binding())
    }

    fn spec(&self) -> Spec {
        Spec {
            image: self.image.clone(),
            labels: BTreeMap::from([(OWNER.into(), "true".into())]),
            mounts: vec![self.mount()],
            ports: vec![self.binding()],
            restart: Restart::UnlessStopped,
            ..Default::default()
        }
    }
}

pub fn in_place(wanted: &Container) -> bool {
    docker::run(Duration::from_secs(30), async |client| {
        Ok(client
            .inspect(&wanted.name)
            .await?
            .is_some_and(|info| wanted.matches(&info) && info.status == "running"))
    })
    .unwrap_or_default()
}

pub fn converge(wanted: &Container) -> Result<bool, String> {
    if !wanted.image.starts_with("sha256:") && !wanted.image.contains("@sha256:") {
        return Err("Reverb image must be pinned by digest".into());
    }
    docker::run(Duration::from_secs(120), async |client| {
        let existing = inspect_owned(&client, &wanted.name).await?;
        if let Some(info) = &existing
            && wanted.matches(info)
        {
            if info.status == "running" {
                return Ok(false);
            }
            return client.start(&info.id).await;
        }
        client.ensure_image(&wanted.image).await?;
        if let Some(info) = existing {
            client.remove(&info).await?;
        }
        let id = client.create(&wanted.name, wanted.spec()).await?;
        client.start(&id).await
    })
    .map_err(|error| error.to_string())
}

async fn inspect_owned(client: &Client, name: &str) -> Result<Option<ContainerMeta>, Failure> {
    let found = client.inspect(name).await?;
    if found.as_ref().is_some_and(|info| !owns(info)) {
        return Err(Failure::new("websocket.container_not_owned"));
    }
    Ok(found)
}

/// Checks before teardown that Orbit can inspect the container and that it owns it.
pub(in crate::executor) fn check_removable(s: &Settings) -> Result<(), String> {
    if !Path::new(orbit_docker::SOCKET).exists() {
        return Ok(());
    }
    let name = name(s);
    docker::run(Duration::from_secs(30), async |client| {
        inspect_owned(&client, &name).await.map(|_| ())
    })
    .map_err(|error| error.to_string())
}

pub fn remove(name: &str) -> Result<bool, String> {
    if !Path::new(orbit_docker::SOCKET).exists() {
        return Ok(false);
    }
    docker::run(Duration::from_secs(60), async |client| {
        let Some(info) = inspect_owned(&client, name).await? else {
            return Ok(false);
        };
        client.remove(&info).await
    })
    .map_err(|error| error.to_string())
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
        assert!(
            install(&s)
                .iter()
                .any(|step| matches!(step, Step::File { owned, content, .. }
            if owned.path == "/etc/tmpfiles.d/orbit-test-reverb.conf"
                && content.starts_with("r! /var/lib/orbit-test/reverb/apps.json ")))
        );
        assert!(uninstall(&s).contains(&Step::RemoveReverb("orbit-test-websocket".into())));
    }
}
