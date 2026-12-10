//! The files inside a development container that name its node: the egress proxy in the runtime environment and apt,
//! FrankenPHP's trusted proxy, and the mail proxies' target. Each node picks its own Instance bridge subnet and Mailpit
//! port, and the Instance image bakes the values of the node it was built on, so a container made or imported
//! elsewhere names another node. [`rewrite`] writes them for this node while the container is stopped, before each
//! boot of a development container (create, a wake that boots, a transfer's import) and with the web folders on a
//! transfer's import and a seed archive's first start, so a boot reads only this node's values and nothing restarts.

use super::super::roles::{Settings, egress, instances};
use super::render::{self, Names, Web};
use super::{AGENT_UID, bridge_gateway, incus, mail};
use crate::{credentials, executor::Context};

pub(super) fn sync_model_env(ctx: &Context, project: &str, name: &str) -> Result<bool, String> {
    let s = ctx.roles.effective();
    if !super::super::role::installed_roles(&s.role_marks())
        .iter()
        .any(|role| role == "app-dev")
    {
        return Ok(false);
    }
    let config = if super::super::roles::ai_forwarder::enabled(&s) {
        let seed =
            credentials::nats_seed(&ctx.nats_credentials).map_err(|error| error.to_string())?;
        let gateway = bridge_gateway(&ctx.roles)?
            .parse()
            .map_err(|_| "the Instance bridge must be IPv4")?;
        Some((gateway, orbit_ai_forwarder::placeholder(&seed, name)))
    } else {
        None
    };
    let client = orbit_incus::Local::default();
    let mut changed = false;
    for (path, contents) in
        orbit_ai_forwarder::model_files(config.as_ref().map(|(ip, token)| (*ip, token.as_str())))
    {
        changed |= if let Some(contents) = contents {
            let (gid, mode) = if path == orbit_ai_forwarder::MODEL_ENV {
                (AGENT_UID, "0640")
            } else {
                (0, "0644")
            };
            incus::push_file_changed(project, name, path, 0, gid, mode, contents.as_bytes())?
        } else {
            let path =
                orbit_incus::FilePath::new(project, name, path).map_err(incus::incus_error)?;
            client
                .delete_file(
                    path,
                    std::time::Instant::now() + std::time::Duration::from_secs(30),
                )
                .map_err(incus::incus_error)?
        };
    }
    Ok(changed)
}

pub(super) fn sync_running_model_env(
    ctx: &Context,
    project: &str,
    name: &str,
) -> Result<(), String> {
    if sync_model_env(ctx, project, name)? {
        let unit = orbit_incus::FilePath::new(project, name, super::conn::UNIT_PATH)
            .map_err(incus::incus_error)?;
        let installed = orbit_incus::Local::default()
            .stat_file(
                unit,
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .map_err(incus::incus_error)?
            .is_some();
        if !installed {
            return Ok(());
        }
        super::wait_systemd(project, name)?;
        incus::exec(project, name, 30, &["systemctl", "daemon-reload"])?;
        incus::exec(
            project,
            name,
            65,
            &["systemctl", "try-restart", super::conn::UNIT],
        )?;
    }
    Ok(())
}

/// One file to write, and whether it is written only over an Orbit-managed file already there (the mail proxies exist
/// only once the mail path was set up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub content: String,
    pub only_over: Option<&'static str>,
}

/// Every node-bound file of a container that runs `selection` on the node whose bridge gateway is `gateway` and whose
/// Mailpit listens on `smtp_port`. `web` is the Instance's web server, when it serves web pages. `pkg_cache` controls
/// whether shared package cache variables are emitted (true only on idmapped-capable development hosts).
pub fn files(
    s: &Settings,
    selection: &instances::Selection,
    gateway: &str,
    smtp_port: u16,
    web: Option<&Web>,
    pkg_cache: bool,
) -> Result<Vec<File>, String> {
    let mut files: Vec<File> =
        instances::node_bound_files(s, selection, &egress::origin(gateway), pkg_cache)
            .into_iter()
            .map(|(path, content)| File {
                path,
                content,
                only_over: None,
            })
            .collect();
    if let Some(web) = web {
        let names = Names {
            prefix: &s.prefix,
            path: "",
            php_bin: "",
        };
        files.push(File {
            path: names.web_config(),
            content: render::web_config(web, gateway, render::Mode::Development)?,
            only_over: None,
        });
    }
    // The mail sockets listen inside the container; only their services name the node's Mailpit.
    files.extend(
        mail::units(&s.prefix, gateway, smtp_port)
            .into_iter()
            .filter(|(unit, _)| unit.ends_with(".service"))
            .map(|(unit, content)| File {
                path: format!("/etc/systemd/system/{unit}"),
                content,
                only_over: Some(mail::MARKER),
            }),
    );
    Ok(files)
}

const LEGACY_RUNTIME_MARKER: &str = "# Managed by Orbit.";

fn stale_runtime_files(prefix: &str) -> &'static [&'static str] {
    if prefix == "orbit" {
        &[]
    } else {
        // Legacy `90-orbit-runtime.*` sorts after `90-orbit-omega-runtime.*` and overwrites PATH and proxy settings.
        &[
            "/etc/systemd/system.conf.d/90-orbit-runtime.conf",
            "/etc/profile.d/90-orbit-runtime.sh",
        ]
    }
}

/// Writes this node's [`files`] into container `name`.
pub fn rewrite(ctx: &Context, project: &str, name: &str, web: Option<&Web>) -> Result<(), String> {
    let s = ctx.roles.effective();
    super::github::rebind(&s.prefix, project, name)?;
    let gateway = bridge_gateway(&s)?;
    sync_model_env(ctx, project, name)?;
    let client = orbit_incus::Local::default();
    for stale in stale_runtime_files(&s.prefix) {
        let managed = incus::pull_file(project, name, stale)?
            .is_some_and(|(bytes, _)| bytes.starts_with(LEGACY_RUNTIME_MARKER.as_bytes()));
        if managed {
            let path =
                orbit_incus::FilePath::new(project, name, stale).map_err(incus::incus_error)?;
            client
                .delete_file(
                    path,
                    std::time::Instant::now() + std::time::Duration::from_secs(30),
                )
                .map_err(incus::incus_error)?;
        }
    }
    let pkg_cache = instances::dev_pkg_cache_supported(
        &client,
        instances::in_container(),
        &instances::pool(&s, super::FLAVOR),
    )?;
    let selection = super::selection(project, name)?;
    for file in files(
        &s,
        &selection,
        &gateway,
        s.mailpit_smtp_port,
        web,
        pkg_cache,
    )? {
        if let Some(marker) = file.only_over {
            let managed = incus::pull_file(project, name, &file.path)?
                .is_some_and(|(bytes, _)| bytes.starts_with(marker.as_bytes()));
            if !managed {
                continue;
            }
        }
        incus::push_file(
            project,
            name,
            &file.path,
            0,
            0,
            "0644",
            file.content.as_bytes(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    /// A container made on node A, whose bridge gateway is 10.10.0.1 and whose Mailpit listens on 1025, is rewritten
    /// for node B (10.20.0.1, 2025): every node-bound file names B, and none still names A.
    #[test]
    fn every_node_bound_file_names_the_destination() {
        let s = settings("orbit-omega");
        let web = Web {
            root: Some("/srv/workspace/public".into()),
            application: "/srv/workspace".into(),
        };
        let sel = instances::legacy_selection();
        let a = files(&s, &sel, "10.10.0.1", 1025, Some(&web), true).unwrap();
        let b = files(&s, &sel, "10.20.0.1", 2025, Some(&web), true).unwrap();
        let paths = |f: &[File]| f.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&a), paths(&b));
        for want in [
            "/etc/systemd/system.conf.d/90-orbit-omega-runtime.conf",
            "/etc/profile.d/90-orbit-omega-runtime.sh",
            "/etc/apt/apt.conf.d/90orbit-omega-egress",
            "/etc/orbit-omega/frankenphp.Caddyfile",
        ] {
            assert!(paths(&b).iter().any(|p| p == want), "{want}");
        }
        assert!(
            b.iter()
                .any(|f| f.path.ends_with(".service") && f.only_over == Some(mail::MARKER))
        );
        for (old, new) in a.iter().zip(&b) {
            assert!(
                old.content.contains("10.10.0.1"),
                "{} names the gateway",
                old.path
            );
            assert!(
                !new.content.contains("10.10.0.1"),
                "{} still names node A",
                new.path
            );
            assert!(
                new.content.contains("10.20.0.1"),
                "{} names node B",
                new.path
            );
        }
        let runtime_conf = &b
            .iter()
            .find(|f| f.path.ends_with("90-orbit-omega-runtime.conf"))
            .unwrap()
            .content;
        assert!(
            runtime_conf
                .contains("NO_PROXY=localhost,127.0.0.1,::1,10.20.0.1,.orbit,.omega,.test,.prod"),
            "{runtime_conf}"
        );
        assert!(
            runtime_conf
                .contains("no_proxy=localhost,127.0.0.1,::1,10.20.0.1,.orbit,.omega,.test,.prod"),
            "{runtime_conf}"
        );
        let caddy = &b
            .iter()
            .find(|f| f.path.ends_with("Caddyfile"))
            .unwrap()
            .content;
        assert!(caddy.contains("trusted_proxies static 10.20.0.1/32"));
        assert!(caddy.contains("remote_ip 10.20.0.1/32"));
        let service = b.iter().find(|f| f.path.ends_with(".service")).unwrap();
        assert!(
            service.content.contains("10.20.0.1:2025"),
            "{}",
            service.content
        );
        // An Instance without web pages has no FrankenPHP configuration to write.
        assert!(
            !paths(&files(&s, &sel, "10.20.0.1", 2025, None, true).unwrap())
                .iter()
                .any(|p| p.ends_with("Caddyfile"))
        );
        // Nested / non-idmapped nodes emit no package cache env vars in runtime files.
        let nested = files(&s, &sel, "10.20.0.1", 2025, None, false).unwrap();
        // The runtime environment names the container's own minors.
        let bun = instances::Selection {
            php: None,
            bun: Some("1.4".into()),
        };
        let shell = files(&s, &bun, "10.20.0.1", 2025, None, false)
            .unwrap()
            .into_iter()
            .find(|f| f.path.ends_with("90-orbit-omega-runtime.sh"))
            .unwrap()
            .content;
        assert!(
            shell.contains("export PATH=/opt/orbit-omega-runtime/bun/1.4/bin:/opt/orbit-omega-runtime/bin:$PATH"),
            "{shell}"
        );
        for f in &nested {
            assert!(
                !f.content.contains(instances::PKG_CACHE_MOUNT),
                "{} must not reference pkg cache on nested node",
                f.path
            );
        }
    }

    #[test]
    fn non_default_prefix_clears_legacy_orbit_runtime_drop_ins() {
        assert_eq!(
            stale_runtime_files("orbit-omega"),
            &[
                "/etc/systemd/system.conf.d/90-orbit-runtime.conf",
                "/etc/profile.d/90-orbit-runtime.sh",
            ]
        );
        assert!(stale_runtime_files("orbit").is_empty());
    }
}
