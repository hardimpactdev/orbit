//! Linux host Conn maintenance. The observer only inspects. A node order
//! publishes the same four releases as the app roles under their role lock.

use super::roles::{self, runtime};
use orbit_agent::{
    conn_guest::{
        self,
        host::{self, HostStation, HostSystem, RunAs, SYSTEMD_UNIT},
    },
    provider_cli::{self, Pin, Target},
};
use orbit_atomic_file::Publish;
use orbit_command::BoundedCommand;
use std::{
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::Duration,
};

const PENDING: &str = "conn.provider_refresh_pending";
const UNAVAILABLE: &str = "conn.host_station_unavailable";
const BUSY: &str = "conn.host_station_busy";

// Conn captures login-shell PATH at startup and again on source-control
// discovery. Prefix it after profile evaluation too. All other invocations
// pass through to the account's original shell unchanged.
pub(crate) const LOGIN: &str = r#"#!/bin/sh
SHELL=${ORBIT_CONN_SHELL:-/bin/bash}
export SHELL
unset ORBIT_CONN_SHELL
if [ "$#" = 2 ] && [ "$1" = -ilc ]; then
    exec "$SHELL" -ilc "export PATH=${0%/*}/bin:\$PATH; $2"
fi
exec "$SHELL" "$@"
"#;

fn path_first(root: &str, path: &str) -> String {
    let bin = runtime::shared_bin(root);
    std::iter::once(bin.as_str())
        .chain(path.split(':').filter(|p| *p != bin))
        .collect::<Vec<_>>()
        .join(":")
}

pub(super) struct Station {
    station: HostStation,
    user: bool,
    configured_path: Option<String>,
    shell: Option<String>,
}

fn discover(host: &dyn HostSystem) -> Result<Option<Station>, &'static str> {
    let mut units = host.descriptors();
    let Some(unit) = units.pop() else {
        return Ok(None);
    };
    if !units.is_empty() {
        return Err("conn.host_station_ambiguous");
    }
    let unit = unit.map_err(|_| UNAVAILABLE)?;
    let station = host::resolve(host, &unit).map_err(|_| "conn.host_station_missing")?;
    let env = |name: &str| {
        unit.environment
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    if unit
        .program
        .iter()
        .any(|arg| arg.starts_with("PATH=") || arg.starts_with("SHELL="))
    {
        return Err(UNAVAILABLE);
    }
    Ok(Some(Station {
        station,
        user: matches!(unit.user, RunAs::Owner(_)),
        configured_path: env("PATH"),
        shell: env("SHELL"),
    }))
}

#[derive(Clone, PartialEq, Eq)]
struct Process {
    pid: u32,
    path: String,
    shell: String,
    original_shell: Option<String>,
    needs_reload: bool,
}

trait Manager {
    fn process(&self, service: &Station) -> Result<Option<Process>, &'static str>;
    fn control(&self, service: &Station, args: &[&str]) -> Result<String, &'static str>;
}

struct Systemd;

impl Manager for Systemd {
    fn control(&self, service: &Station, args: &[&str]) -> Result<String, &'static str> {
        let mut command = BoundedCommand::new("systemctl", Duration::from_secs(90));
        if service.user {
            command
                .arg("--user")
                .arg(format!("--machine={}@.host", service.station.account.name));
        }
        command.args(args).sensitive();
        let out = command.run().map_err(|_| UNAVAILABLE)?;
        if !out.success() {
            return Err(UNAVAILABLE);
        }
        Ok(out.stdout_lossy())
    }

    fn process(&self, service: &Station) -> Result<Option<Process>, &'static str> {
        let out = self.control(
            service,
            &[
                "show",
                "--property=ActiveState,MainPID,FragmentPath,NeedDaemonReload",
                SYSTEMD_UNIT,
            ],
        )?;
        let prop = |key: &str| {
            out.lines()
                .find_map(|line| {
                    line.split_once('=')
                        .filter(|(k, _)| *k == key)
                        .map(|(_, v)| v)
                })
                .ok_or(UNAVAILABLE)
        };
        if Path::new(prop("FragmentPath")?) != service.station.source {
            return Err(UNAVAILABLE);
        }
        match prop("ActiveState")? {
            "inactive" | "failed" => return Ok(None),
            "active" => {}
            _ => return Err(BUSY),
        }
        let pid = prop("MainPID")?
            .parse::<u32>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or(UNAVAILABLE)?;
        let dir = PathBuf::from(format!("/proc/{pid}"));
        if fs::metadata(&dir).map_err(|_| UNAVAILABLE)?.uid() != service.station.account.uid
            || fs::read_link(dir.join("exe")).map_err(|_| UNAVAILABLE)?
                != service
                    .station
                    .binary
                    .canonicalize()
                    .map_err(|_| UNAVAILABLE)?
        {
            return Err(UNAVAILABLE);
        }
        let bytes =
            zeroize::Zeroizing::new(fs::read(dir.join("environ")).map_err(|_| UNAVAILABLE)?);
        let value = |key: &[u8]| {
            bytes
                .split(|b| *b == 0)
                .find_map(|pair| pair.strip_prefix(key))
                .and_then(|b| std::str::from_utf8(b).ok())
                .map(str::to_owned)
        };
        Ok(Some(Process {
            pid,
            path: value(b"PATH=").ok_or(UNAVAILABLE)?,
            shell: value(b"SHELL=").unwrap_or_default(),
            original_shell: value(b"ORBIT_CONN_SHELL="),
            needs_reload: prop("NeedDaemonReload")? == "yes",
        }))
    }
}

pub(crate) struct Host<'a> {
    root: String,
    cache: String,
    station: Option<orbit_proto::station::StationIdentity>,
    systemd: PathBuf,
    pending: PathBuf,
    host: &'a dyn HostSystem,
    manager: &'a dyn Manager,
    pins: [Pin; 4],
    inspect: runtime::Inspect,
}

impl Host<'_> {
    pub fn live(s: &roles::Settings) -> Host<'static> {
        Host {
            root: runtime::root(s),
            #[cfg(not(test))]
            cache: runtime::cache(s),
            #[cfg(test)]
            cache: format!("{}/runtime-parts", s.state),
            station: s.station.clone(),
            systemd: "/etc/systemd".into(),
            pending: Path::new(&s.state).join("provider-refresh.pending"),
            #[cfg(not(test))]
            host: &host::LiveHost { user: None },
            #[cfg(test)]
            host: &tests::Absent,
            inspect: runtime::Inspect::system(),
            manager: &Systemd,
            pins: Target::LinuxX64.pins(),
        }
    }

    fn installed(&self) -> bool {
        let root = Path::new(&self.root);
        self.pins.iter().all(|pin| {
            let name = pin.cli.folder();
            provider_cli::installed(root, pin.cli, pin.version, pin.artifact.sha256)
                && fs::read_link(root.join(name).join("current"))
                    .is_ok_and(|v| v == Path::new(pin.version))
                && fs::read_link(root.join("bin").join(name))
                    .is_ok_and(|v| v == Path::new(&pin.cli.bin_target()))
        })
    }

    // EnvironmentFile takes precedence over Environment, including the user's
    // existing files. The user manager expands %U to its own uid. Never write
    // through a user-owned parent directory as root.
    fn files(
        &self,
        service: &Station,
        process: Option<&Process>,
    ) -> Result<[(PathBuf, String, u32); 3], &'static str> {
        let scope = if service.user { "user" } else { "system" };
        let folder = self.systemd.join(scope).join("conn-server.service.d");
        let file = if service.user {
            "orbit-provider-%U.env"
        } else {
            "orbit-provider.env"
        };
        let config = folder.join(file);
        let dropin = format!("[Service]\nEnvironmentFile=-{}\n", config.display());
        let mut path = process
            .map(|p| p.path.clone())
            .or_else(|| service.configured_path.clone())
            .ok_or(UNAVAILABLE)?;
        // Local drop-ins may add entries absent from the base unit.
        if let Some(configured) = &service.configured_path {
            for entry in configured.split(':') {
                if !path.split(':').any(|p| p == entry) {
                    path.push(':');
                    path.push_str(entry);
                }
            }
        }
        let shell = service
            .shell
            .as_deref()
            .or_else(|| process.and_then(|p| p.original_shell.as_deref().or(Some(&p.shell))))
            .filter(|s| !s.is_empty())
            .unwrap_or("/bin/bash");
        if !shell.starts_with('/')
            || shell == format!("{}/conn-login", self.root)
            || [path.as_str(), shell]
                .iter()
                .any(|s| s.contains(['\n', '\r', '\'']))
        {
            return Err(UNAVAILABLE);
        }
        let env = format!(
            "PATH='{}'\nSHELL='{}/conn-login'\nORBIT_CONN_SHELL='{shell}'\n",
            path_first(&self.root, &path),
            self.root
        );
        Ok([
            (
                Path::new(&self.root).join("conn-login"),
                LOGIN.into(),
                0o755,
            ),
            (
                folder.join(file.replace("%U", &service.station.account.uid.to_string())),
                env,
                0o644,
            ),
            (folder.join("99-orbit-provider.conf"), dropin, 0o644),
        ])
    }

    fn correct(&self, p: &Process) -> bool {
        p.path.split(':').next() == Some(&runtime::shared_bin(&self.root))
            && p.shell == format!("{}/conn-login", self.root)
            && !p.needs_reload
    }

    fn drift(&self, service: &Station) -> Result<bool, &'static str> {
        let process = self.manager.process(service)?;
        Ok(process.as_ref().is_some_and(|p| !self.correct(p))
            || self
                .files(service, process.as_ref())?
                .iter()
                .any(|(path, data, mode)| {
                    fs::read(path).ok().as_deref() != Some(data.as_bytes())
                        || !fs::symlink_metadata(path)
                            .is_ok_and(|m| m.is_file() && m.mode() & 0o777 == *mode)
                }))
    }

    pub fn needs_work(&self) -> bool {
        if Target::native() != Some(Target::LinuxX64) {
            return false;
        }
        if self.pending.exists() {
            return true;
        }
        match discover(self.host) {
            Ok(None) => false,
            Err(_) => true,
            Ok(Some(service)) => {
                !self.installed()
                    || self.drift(&service).unwrap_or(true)
                    || self.has_disposable_parts()
            }
        }
    }

    pub(crate) fn has_disposable_parts(&self) -> bool {
        runtime::disposable_parts(
            Path::new(&self.root),
            Path::new(&self.cache),
            &[self.station.as_ref()],
        )
        .next()
        .is_some()
    }

    pub(super) fn reclaim_parts(&self, planned: &roles::Settings, persisted: &roles::Settings) {
        runtime::reclaim_parts(
            Path::new(&self.root),
            Path::new(&self.cache),
            &[planned.station.as_ref(), persisted.station.as_ref()],
        );
    }

    pub fn reconcile(
        &self,
        run: &mut roles::Run,
        requested: bool,
        changed: bool,
        app_attempted: bool,
    ) -> Result<(), &'static str> {
        if Target::native() != Some(Target::LinuxX64) {
            return Ok(());
        }
        let mark_pending = || {
            orbit_atomic_file::publish_file_if_changed(&self.pending, b"pending\n", 0o600)
                .map_err(|_| PENDING)
        };
        let service = match discover(self.host) {
            Ok(Some(service)) => service,
            Ok(None) => {
                // The service was removed. Report a missed request once, but
                // leave no work for the next observation of this host.
                let pending = self.pending.try_exists().map_err(|_| PENDING)?;
                if pending {
                    fs::remove_file(&self.pending).map_err(|_| PENDING)?;
                }
                if requested || pending {
                    return Err("conn.host_station_missing");
                }
                return Ok(());
            }
            Err(problem) => {
                // An unreadable or ambiguous descriptor is not proof of removal.
                if requested || changed {
                    mark_pending()?;
                }
                return Err(problem);
            }
        };
        let install = !self.installed();
        if !install && !changed && !self.pending.exists() && !self.drift(&service)? {
            return Ok(());
        }
        mark_pending()?;
        let failed = install
            && (app_attempted || run.providers(&self.root, &self.cache, self.pins).is_err());
        if failed && !changed && !run.provider_changed {
            return Err("conn.provider_install_failed");
        }
        if install && !failed && !app_attempted {
            runtime::prune_providers(Path::new(&self.root), &self.inspect);
        }
        let process = self.manager.process(&service)?;
        let mut written = false;
        for (path, data, mode) in self.files(&service, process.as_ref())? {
            written |= Publish::new(mode)
                .create_parent(0o755)
                .write_if_changed(&path, data.as_bytes())
                .map_err(|_| UNAVAILABLE)?;
        }
        if written || process.as_ref().is_some_and(|p| p.needs_reload) {
            self.manager.control(&service, &["daemon-reload"])?;
        }
        match self.manager.process(&service)? {
            Some(current) => self.refresh(&service, &current)?,
            None if process.is_some() => return Err(PENDING),
            None => {}
        }
        if failed {
            return Err("conn.provider_install_failed");
        }
        fs::remove_file(&self.pending).map_err(|_| PENDING)?;
        Ok(())
    }

    fn refresh(&self, service: &Station, process: &Process) -> Result<(), &'static str> {
        let station = &service.station;
        let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, station.port);
        let matches =
            || conn_guest::environment(at).is_ok_and(|env| env.id == station.environment_id);
        let cli = |args: &[&str]| station.cli(args);
        if !matches() {
            return Err(UNAVAILABLE);
        }
        let serving_pid = if self.correct(process) {
            process.pid
        } else {
            let idle = conn_guest::with_provider_session(at, &cli, |token| {
                conn_guest::idle_for_adoption(at, token)
            });
            if idle != Ok(true) || self.manager.process(service)?.as_ref() != Some(process) {
                return Err(BUSY);
            }
            self.manager
                .control(service, &["try-restart", SYSTEMD_UNIT])?;
            let next = self.manager.process(service)?.ok_or(PENDING)?;
            if next.pid == process.pid || !self.correct(&next) || !matches() {
                return Err(PENDING);
            }
            next.pid
        };
        conn_guest::with_provider_session(at, &cli, |token| {
            conn_guest::refresh_providers_if_needed(
                at,
                token,
                &self.pins.map(|p| p.cli.driver()),
                true,
            )
        })
        .map_err(|_| PENDING)?;
        // A successful RPC belongs only to the process we authenticated.
        let current = self.manager.process(service)?.ok_or(PENDING)?;
        if current.pid != serving_pid || !self.correct(&current) {
            return Err(PENDING);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
