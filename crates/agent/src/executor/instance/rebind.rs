//! The files inside a development container that name its node: the egress proxy in the runtime environment and apt,
//! FrankenPHP's trusted proxy, and the mail proxies' target. Each node picks its own Instance bridge subnet and Mailpit
//! port, and the Instance image bakes the values of the node it was built on, so a container made or imported
//! elsewhere names another node. [`rewrite`] writes them for this node while the container is stopped, before each
//! boot of a development container (create, a wake that boots, a transfer's import) and with the web folders on a
//! transfer's import and a seed archive's first start, so a boot reads only this node's values and nothing restarts.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use super::super::roles::{Settings, egress, instances};
use super::render::{self, Names, Web};
use super::{bridge_gateway, incus, mail};
use crate::{credentials, executor::Context};

/// Removes a legacy regular `/home/agent/.orbit-model.env` without touching symlinks or directories.
pub(super) fn remove_legacy_model_env(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let legacy = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::LEGACY_MODEL_ENV)
        .map_err(incus::incus_error)?;
    match client
        .stat_file(legacy, deadline)
        .map_err(incus::incus_error)?
    {
        Some(info) if info.kind == orbit_incus::FileKind::File => client
            .delete_file(legacy, deadline)
            .map_err(incus::incus_error),
        _ => Ok(false),
    }
}

/// The largest Codex user configuration [`remove_obsolete_codex_provider`] reads.
const CODEX_USER_CONFIG_MAX: usize = 1024 * 1024;

/// Removes the obsolete Orbit provider that earlier Instance images left in Codex's user configuration
/// ([`orbit_ai_forwarder::without_obsolete_codex_provider`]), keeping the file's other settings, owner and mode. Only a
/// regular file in a real `~/.codex` folder is read; a link or anything else stays untouched. Answers whether it
/// changed the file.
pub(super) fn remove_obsolete_codex_provider(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let folder = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::CODEX_USER_DIR)
        .map_err(incus::incus_error)?;
    let file = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::CODEX_USER_CONFIG)
        .map_err(incus::incus_error)?;
    let is = |path, kind| {
        client
            .stat_file(path, deadline)
            .map(|info| info.is_some_and(|info| info.kind == kind))
            .map_err(incus::incus_error)
    };
    let backup =
        orbit_incus::FilePath::new(project, name, CODEX_USER_BACKUP).map_err(incus::incus_error)?;
    if !is(folder, orbit_incus::FileKind::Directory)? {
        return Ok(false);
    }
    if is(backup, orbit_incus::FileKind::File)?
        && !settle_codex_user_backup(client, file, backup, deadline)?
    {
        return Ok(false);
    }
    if !is(file, orbit_incus::FileKind::File)? {
        return Ok(false);
    }
    let mut held = Capped::default();
    let Some(owner) = client
        .get_file(file, &mut held, deadline)
        .map_err(incus::incus_error)?
    else {
        return Ok(false);
    };
    let Some(migrated) = (!held.over)
        .then_some(held.bytes.as_slice())
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(orbit_ai_forwarder::without_obsolete_codex_provider)
    else {
        return Ok(false);
    };
    // In a stopped container publishing removes the file before it writes the new one, so the original is kept beside
    // it first: a write that fails leaves the user's settings in the file or in the backup, never in neither, and the
    // next sync settles the backup.
    client
        .publish_file(backup, owner, &held.bytes, deadline)
        .map_err(incus::incus_error)?;
    client
        .publish_file(file, owner, migrated.as_bytes(), deadline)
        .map_err(|error| {
            format!(
                "{}; the earlier Codex user configuration is kept at {CODEX_USER_BACKUP}",
                incus::incus_error(error)
            )
        })?;
    client
        .delete_file(backup, deadline)
        .map_err(incus::incus_error)?;
    Ok(true)
}

/// Where [`remove_obsolete_codex_provider`] keeps the original user configuration until the migrated one is written.
const CODEX_USER_BACKUP: &str = "/home/agent/.codex/config.toml.orbit-backup";

/// Settles the backup an interrupted migration left: restores it when the configuration is gone, and otherwise drops
/// it, since the configuration there is the original, the migrated one or one the user wrote since. Answers false when
/// it leaves the backup alone.
fn settle_codex_user_backup(
    client: &orbit_incus::Local,
    file: orbit_incus::FilePath<'_>,
    backup: orbit_incus::FilePath<'_>,
    deadline: Instant,
) -> Result<bool, String> {
    if client
        .stat_file(file, deadline)
        .map_err(incus::incus_error)?
        .is_none()
    {
        let mut held = Capped::default();
        let Some(owner) = client
            .get_file(backup, &mut held, deadline)
            .map_err(incus::incus_error)?
        else {
            return Ok(false);
        };
        if held.over {
            return Ok(false);
        }
        client
            .publish_file(file, owner, &held.bytes, deadline)
            .map_err(incus::incus_error)?;
    }
    client
        .delete_file(backup, deadline)
        .map_err(incus::incus_error)?;
    Ok(true)
}

/// A buffer that keeps at most [`CODEX_USER_CONFIG_MAX`] bytes and notes whether there were more, so a larger file is
/// left alone.
#[derive(Default)]
struct Capped {
    bytes: Vec<u8>,
    over: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len() + buf.len() > CODEX_USER_CONFIG_MAX {
            self.over = true;
        } else {
            self.bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes or removes the model routing files and removes the obsolete Codex provider from the user layer. Answers
/// whether the Conn Server's own environment changed (its environment file, drop-in or the legacy file), which only a
/// restart applies. Codex reads its configuration each time it starts, so a change to its configuration alone leaves
/// the running Conn Server, and the turns it runs, alone.
fn sync_model_files(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    config: Option<(Ipv4Addr, &str)>,
) -> Result<bool, String> {
    let mut changed = false;
    for (path, contents) in orbit_ai_forwarder::model_files(config) {
        let file_changed = if let Some(contents) = contents {
            let mode = if path == orbit_ai_forwarder::MODEL_ENV {
                "0600"
            } else {
                "0644"
            };
            incus::push_file_changed_with(
                client,
                project,
                name,
                path,
                0,
                0,
                mode,
                contents.as_bytes(),
            )?
        } else {
            let path =
                orbit_incus::FilePath::new(project, name, path).map_err(incus::incus_error)?;
            client
                .delete_file(path, Instant::now() + Duration::from_secs(30))
                .map_err(incus::incus_error)?
        };
        changed |= file_changed && path != orbit_ai_forwarder::CODEX_CONFIG;
    }
    remove_obsolete_codex_provider(
        client,
        project,
        name,
        Instant::now() + Duration::from_secs(30),
    )?;
    changed |= remove_legacy_model_env(
        client,
        project,
        name,
        Instant::now() + Duration::from_secs(30),
    )?;
    Ok(changed)
}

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
    sync_model_files(
        &client,
        project,
        name,
        config.as_ref().map(|(ip, token)| (*ip, token.as_str())),
    )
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
    rt: &instances::Runtime,
    gateway: &str,
    smtp_port: u16,
    web: Option<&Web>,
    pkg_cache: bool,
) -> Result<Vec<File>, String> {
    let mut files: Vec<File> =
        instances::node_bound_files(s, rt, &egress::origin(gateway), pkg_cache)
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
    let rt = super::runtime(project, name)?;
    for file in files(&s, &rt, &gateway, s.mailpit_smtp_port, web, pkg_cache)? {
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
        let sel = instances::Runtime::Legacy;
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
        let bun = instances::Runtime::Selected(instances::Selection {
            php: None,
            bun: Some("1.4".into()),
        });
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

    const DIR: &[u8] = b"HTTP/1.0 200 OK\r\nX-Incus-type: directory\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: 0\r\n\r\n";
    const OK: &[u8] = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
    const MISSING: &[u8] = b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    const CONN_PARENTS: &[&str] = &[
        "%2Fetc",
        "%2Fetc%2Fsystemd",
        "%2Fetc%2Fsystemd%2Fsystem",
        "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d",
    ];
    const CODEX_PARENTS: &[&str] = &["%2Fetc", "%2Fetc%2Fcodex"];
    const ENV_PATH: &str = "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d%2Fmodel.env";
    const DROP_IN_PATH: &str =
        "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d%2F90-orbit-model.conf";
    const CODEX_PATH: &str = "%2Fetc%2Fcodex%2Fconfig.toml";
    const LEGACY_PATH: &str = "%2Fhome%2Fagent%2F.orbit-model.env";
    const CODEX_USER_DIR_PATH: &str = "%2Fhome%2Fagent%2F.codex";
    const CODEX_USER_PATH: &str = "%2Fhome%2Fagent%2F.codex%2Fconfig.toml";
    const CODEX_USER_BACKUP_PATH: &str = "%2Fhome%2Fagent%2F.codex%2Fconfig.toml.orbit-backup";

    fn file_resp(mode: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: {mode}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn exchange(
        fake: &orbit_incus::fake::Fake,
        method: &str,
        path: &str,
        headers: &[&str],
        body: &[u8],
        reply: &[u8],
    ) {
        fake.file_exchange(
            &format!("{method} /1.0/instances/demo/files?project=orbit-dev&path={path} HTTP/1.0"),
            headers,
            body,
            reply,
        );
    }

    /// The exchanges that ensure `target` holds `body` in the stopped container `demo`: a write when `held` is false,
    /// only the stat and read-back when it already holds it.
    fn expect_model_file(
        fake: &orbit_incus::fake::Fake,
        (target, parents, mode, body): (&str, &[&str], &str, &[u8]),
        held: bool,
    ) {
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(fake, method, path, headers, body, reply);
        };
        // ensure_parents
        for p in parents {
            ex("HEAD", p, &[], b"", DIR);
        }
        if held {
            ex("HEAD", target, &[], b"", &file_resp(mode, b""));
            ex("GET", target, &[], b"", &file_resp(mode, body));
            return;
        }
        // ensure_file: missing leaf + parent dir check
        ex("HEAD", target, &[], b"", MISSING);
        ex("HEAD", parents[parents.len() - 1], &[], b"", DIR);
        // publish_file (stopped): leaf stat + put + readback
        ex("HEAD", target, &[], b"", MISSING);
        ex(
            "POST",
            target,
            &[
                "X-Incus-type: file",
                "X-Incus-uid: 0",
                "X-Incus-gid: 0",
                &format!("X-Incus-mode: {mode}"),
            ],
            body,
            OK,
        );
        ex("HEAD", target, &[], b"", &file_resp(mode, b""));
        // ensure_file readback
        ex("GET", target, &[], b"", &file_resp(mode, body));
    }

    /// A stopped container `demo` in `orbit-dev` and the model files for a fixture forwarder.
    fn model_files_fixture() -> (
        orbit_incus::fake::Fake,
        (Ipv4Addr, &'static str),
        [Vec<u8>; 3],
    ) {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            serde_json::json!({"status": "Stopped"}),
        );
        let config = (Ipv4Addr::new(10, 253, 7, 1), "fixture");
        let bodies = orbit_ai_forwarder::model_files(Some(config)).map(|(_, body)| {
            body.expect("enabled forwarding writes every file")
                .into_bytes()
        });
        (fake, config, bodies)
    }

    #[test]
    fn sync_model_files_writes_conn_and_codex_files_and_removes_legacy_env() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        for file in [
            (ENV_PATH, CONN_PARENTS, "0600", env.as_slice()),
            (DROP_IN_PATH, CONN_PARENTS, "0644", drop_in.as_slice()),
            (CODEX_PATH, CODEX_PARENTS, "0644", codex.as_slice()),
        ] {
            expect_model_file(&fake, file, false);
        }
        exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        // Legacy regular file in `/home/agent` is removed.
        exchange(
            &fake,
            "HEAD",
            LEGACY_PATH,
            &[],
            b"",
            &file_resp("0640", b""),
        );
        exchange(&fake, "DELETE", LEGACY_PATH, &[], b"", OK);

        assert!(sync_model_files(&local, "orbit-dev", "demo", Some(config)).expect("sync"));
        fake.assert_file_exchanges_finished();
    }

    /// An Instance whose Conn Server already has its model environment gains Codex's configuration without the restart
    /// that would end the turns its Conn Server runs.
    #[test]
    fn sync_model_files_adds_codex_config_without_a_conn_restart() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        expect_model_file(&fake, (ENV_PATH, CONN_PARENTS, "0600", &env), true);
        expect_model_file(&fake, (DROP_IN_PATH, CONN_PARENTS, "0644", &drop_in), true);
        expect_model_file(&fake, (CODEX_PATH, CODEX_PARENTS, "0644", &codex), false);
        exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        exchange(&fake, "HEAD", LEGACY_PATH, &[], b"", MISSING);

        assert!(!sync_model_files(&local, "orbit-dev", "demo", Some(config)).expect("sync"));
        fake.assert_file_exchanges_finished();
    }

    /// `agent`'s file of `kind` holding `body`.
    fn agent_resp(kind: &str, mode: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 2750\r\nX-Incus-mode: {mode}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// The user layer every Instance cloned from the earlier image holds: the obsolete provider and project trust.
    const IMAGE_USER_CONFIG: &str = "check_for_update_on_startup = false\nmodel_provider = \"orbit\"\n\n[model_providers.orbit]\nname = \"Orbit\"\nbase_url = \"http://10.253.0.1:8319/v1\"\nenv_key = \"ORBIT_MODEL_KEY\"\nwire_api = \"responses\"\nsupports_websockets = false\n\n[projects.\"/srv/workspace\"]\ntrust_level = \"trusted\"\n";

    /// An Instance cloned from the earlier image loses the obsolete provider from Codex's user layer, keeping its other
    /// settings, owner and mode, and its Conn Server keeps running.
    #[test]
    fn sync_model_files_removes_the_obsolete_codex_provider_without_a_conn_restart() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        expect_model_file(&fake, (ENV_PATH, CONN_PARENTS, "0600", &env), true);
        expect_model_file(&fake, (DROP_IN_PATH, CONN_PARENTS, "0644", &drop_in), true);
        expect_model_file(&fake, (CODEX_PATH, CODEX_PARENTS, "0644", &codex), true);
        let migrated = b"check_for_update_on_startup = false\n\n[projects.\"/srv/workspace\"]\ntrust_level = \"trusted\"\n";
        let user = |method, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(&fake, method, CODEX_USER_PATH, headers, body, reply);
        };
        exchange(
            &fake,
            "HEAD",
            CODEX_USER_DIR_PATH,
            &[],
            b"",
            &agent_resp("directory", "0700", b""),
        );
        exchange(&fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", MISSING);
        user("HEAD", &[], b"", &agent_resp("file", "0600", b""));
        user(
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", IMAGE_USER_CONFIG.as_bytes()),
        );
        expect_stopped_migration(&fake, migrated, OK);
        exchange(&fake, "DELETE", CODEX_USER_BACKUP_PATH, &[], b"", OK);
        exchange(&fake, "HEAD", LEGACY_PATH, &[], b"", MISSING);

        assert!(!sync_model_files(&local, "orbit-dev", "demo", Some(config)).expect("sync"));
        fake.assert_file_exchanges_finished();
    }

    /// Publishing in the stopped container `demo`: the original is kept as agent's backup, then the file is removed
    /// and written with `migrated`, which `reply` answers.
    fn expect_stopped_migration(fake: &orbit_incus::fake::Fake, migrated: &[u8], reply: &[u8]) {
        let agent_file = [
            "X-Incus-type: file",
            "X-Incus-uid: 2750",
            "X-Incus-gid: 2750",
            "X-Incus-mode: 0600",
        ];
        let at = |path, method, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(fake, method, path, headers, body, reply);
        };
        let held = agent_resp("file", "0600", b"");
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", MISSING);
        at(
            CODEX_USER_BACKUP_PATH,
            "POST",
            &agent_file,
            IMAGE_USER_CONFIG.as_bytes(),
            OK,
        );
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", &held);
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(CODEX_USER_PATH, "DELETE", &[], b"", OK);
        at(CODEX_USER_PATH, "POST", &agent_file, migrated, reply);
        if reply == OK {
            at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        }
    }

    /// A write that fails after a stopped container's file was removed leaves the original in the backup and says so.
    #[test]
    fn a_failed_codex_user_config_write_keeps_the_original_as_backup() {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            serde_json::json!({"status": "Stopped"}),
        );
        let local = orbit_incus::Local::at(&fake.socket());
        exchange(
            &fake,
            "HEAD",
            CODEX_USER_DIR_PATH,
            &[],
            b"",
            &agent_resp("directory", "0700", b""),
        );
        exchange(&fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", MISSING);
        exchange(
            &fake,
            "HEAD",
            CODEX_USER_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", b""),
        );
        exchange(
            &fake,
            "GET",
            CODEX_USER_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", IMAGE_USER_CONFIG.as_bytes()),
        );
        let migrated =
            orbit_ai_forwarder::without_obsolete_codex_provider(IMAGE_USER_CONFIG).unwrap();
        expect_stopped_migration(
            &fake,
            migrated.as_bytes(),
            b"HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n",
        );

        let error = remove_obsolete_codex_provider(
            &local,
            "orbit-dev",
            "demo",
            Instant::now() + Duration::from_secs(5),
        )
        .expect_err("the write failed");
        assert!(
            error.contains("/home/agent/.codex/config.toml.orbit-backup"),
            "{error}"
        );
        fake.assert_file_exchanges_finished();
    }

    /// A backup an interrupted migration left with the file gone is restored and the migration completes; no backup
    /// remains.
    #[test]
    fn an_interrupted_migration_is_restored_and_completed() {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            serde_json::json!({"status": "Stopped"}),
        );
        let local = orbit_incus::Local::at(&fake.socket());
        let original = IMAGE_USER_CONFIG.as_bytes();
        let held = agent_resp("file", "0600", b"");
        let agent_file = [
            "X-Incus-type: file",
            "X-Incus-uid: 2750",
            "X-Incus-gid: 2750",
            "X-Incus-mode: 0600",
        ];
        let at = |path, method, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(&fake, method, path, headers, body, reply);
        };
        at(
            CODEX_USER_DIR_PATH,
            "HEAD",
            &[],
            b"",
            &agent_resp("directory", "0700", b""),
        );
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", &held);
        // The file is gone: the backup is put back, then dropped.
        at(CODEX_USER_PATH, "HEAD", &[], b"", MISSING);
        at(
            CODEX_USER_BACKUP_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", original),
        );
        at(CODEX_USER_PATH, "HEAD", &[], b"", MISSING);
        at(CODEX_USER_PATH, "POST", &agent_file, original, OK);
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(CODEX_USER_BACKUP_PATH, "DELETE", &[], b"", OK);
        // Then the migration runs as usual.
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(
            CODEX_USER_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", original),
        );
        let migrated =
            orbit_ai_forwarder::without_obsolete_codex_provider(IMAGE_USER_CONFIG).unwrap();
        expect_stopped_migration(&fake, migrated.as_bytes(), OK);
        at(CODEX_USER_BACKUP_PATH, "DELETE", &[], b"", OK);

        assert!(
            remove_obsolete_codex_provider(
                &local,
                "orbit-dev",
                "demo",
                Instant::now() + Duration::from_secs(5),
            )
            .expect("restored and migrated")
        );
        fake.assert_file_exchanges_finished();
    }

    /// A linked `config.toml` or `~/.codex` is never read or written.
    #[test]
    fn remove_obsolete_codex_provider_ignores_links() {
        let link = agent_resp("symlink", "0777", b"");
        for (dir, file) in [(DIR, Some(link.as_slice())), (link.as_slice(), None)] {
            let fake = orbit_incus::fake::Fake::new();
            let local = orbit_incus::Local::at(&fake.socket());
            exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", dir);
            if let Some(file) = file {
                exchange(&fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", MISSING);
                exchange(&fake, "HEAD", CODEX_USER_PATH, &[], b"", file);
            }
            let changed = remove_obsolete_codex_provider(
                &local,
                "orbit-dev",
                "demo",
                Instant::now() + Duration::from_secs(5),
            )
            .expect("link ignored");
            assert!(!changed);
            fake.assert_file_exchanges_finished();
        }
    }

    #[test]
    fn remove_legacy_model_env_ignores_symlinks() {
        let fake = orbit_incus::fake::Fake::new();
        let local = orbit_incus::Local::at(&fake.socket());
        let symlink = b"HTTP/1.0 200 OK\r\nX-Incus-type: symlink\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 2750\r\nX-Incus-mode: 0777\r\nContent-Length: 0\r\n\r\n";
        fake.file_exchange(
            "HEAD /1.0/instances/demo/files?project=orbit-dev&path=%2Fhome%2Fagent%2F.orbit-model.env HTTP/1.0",
            &[],
            b"",
            symlink,
        );
        let removed = remove_legacy_model_env(
            &local,
            "orbit-dev",
            "demo",
            Instant::now() + Duration::from_secs(5),
        )
        .expect("symlink ignored");
        assert!(!removed);
        fake.assert_file_exchanges_finished();
    }
}
