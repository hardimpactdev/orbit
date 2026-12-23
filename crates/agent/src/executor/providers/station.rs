//! Adoption of an existing standalone service. The Instance runtime and unit
//! files are never publication targets here. The caller holds the role lock.

use super::{Host, Process, SYSTEMD_UNIT, Station, UNAVAILABLE, discover, roles, runtime};
use orbit_agent::{conn_guest, provider_cli::Target};
use orbit_proto::station::{HostStationObservation, HostStationPending, StationPin};
use std::{
    fs,
    net::SocketAddrV4,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const PROBE: &str = "conn.host_station_probe_failed";
const HEALTH: &str = "conn.host_station_health_failed";
const IDENTITY: &str = "conn.host_station_identity_failed";
const ROLLBACK: &str = "conn.host_station_rollback_failed";

fn healthy(service: &Station, at: SocketAddrV4) -> bool {
    conn_guest::environment(at).is_ok_and(|env| env.id == service.station.environment_id)
        && conn_guest::http(at, "GET", "/health", None, None).is_ok_and(|(status, body)| {
            status == 200
                && serde_json::from_str::<serde_json::Value>(&body)
                    .is_ok_and(|doc| doc["status"] == "ok" && doc["server"] == "conn-server")
        })
}

fn replace_link(current: &Path, target: &Path) -> std::io::Result<()> {
    let next = current.with_file_name(format!(".current-{}", uuid::Uuid::new_v4()));
    symlink(target, &next)?;
    fs::rename(&next, current).inspect_err(|_| {
        let _ = fs::remove_file(next);
    })
}

fn release(binary: &Path) -> Option<&str> {
    if binary.file_name()? != "conn-server" {
        return None;
    }
    let id = binary.parent()?.file_name()?.to_str()?;
    // The standalone installer also names builds <version>-station-<short commit>.
    (runtime::station::is_station_id(id)
        || id.split_once("-station-").is_some_and(|(version, hash)| {
            runtime::station::is_semver_release(version)
                && hash.len() == 12
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }))
    .then_some(id)
}

impl Host<'_> {
    fn managed_service(&self) -> Result<Option<Station>, &'static str> {
        if Target::native() != Some(Target::LinuxX64) {
            return Err(UNAVAILABLE);
        }
        let Some(service) = discover(self.host)? else {
            return Ok(None);
        };
        let root = self.opt.join("conn-server");
        if service.station.binary != root.join("current/conn-server")
            || !fs::symlink_metadata(&root).is_ok_and(|m| m.is_dir())
        {
            return Err(UNAVAILABLE);
        }
        Ok(Some(service))
    }

    fn release<'a>(&self, binary: &'a Path) -> Option<&'a str> {
        let binary = binary.strip_prefix(self.opt.join("conn-server")).ok()?;
        release(binary)
    }

    fn outcome_path(&self) -> PathBuf {
        self.pending.with_file_name("host-station.pending")
    }

    pub(crate) fn observe_station(&self) -> Result<Option<HostStationObservation>, &'static str> {
        let Some(service) = self.managed_service()? else {
            return Ok(None);
        };
        let pending = match fs::read(self.outcome_path()) {
            Ok(raw) => Some(serde_json::from_slice(&raw).unwrap_or(HostStationPending::Unknown)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => Some(HostStationPending::Unknown),
        };
        let running = match self.manager.inspect(&service) {
            Ok(None) if pending.is_none() => return Ok(None),
            result => result.ok().flatten(),
        };
        let active = running
            .as_ref()
            .and_then(|r| self.release(&r.binary))
            .map(str::to_owned);
        let healthy = active.is_some()
            && running.and_then(|r| r.checked.ok()).is_some_and(|p| {
                !p.needs_reload
                    && self.endpoint(&p).is_ok_and(|at| healthy(&service, at))
                    && self.manager.process(&service).ok().flatten().as_ref() == Some(&p)
            });
        Ok(Some(HostStationObservation {
            active,
            healthy,
            pending,
        }))
    }

    pub(crate) fn adopt_station(&self, pin: &StationPin) -> Result<(), &'static str> {
        let result = self.cutover(pin);
        let path = self.outcome_path();
        let pending = match result {
            Ok(()) => {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Err("conn.host_station_state_failed"),
                }
                return Ok(());
            }
            Err(super::BUSY) => HostStationPending::Busy,
            Err(PROBE | UNAVAILABLE) => HostStationPending::ProbeFailed,
            Err(_) => HostStationPending::Failed,
        };
        if orbit_atomic_file::Publish::new(0o600)
            .create_parent(0o700)
            .write_if_changed(
                &path,
                &serde_json::to_vec(&pending).expect("serializable Station outcome"),
            )
            .is_err()
        {
            tracing::warn!("could not persist standalone Station outcome");
        }
        result
    }

    fn cutover(&self, pin: &StationPin) -> Result<(), &'static str> {
        pin.validate()
            .map_err(|_| "conn.host_station_pin_invalid")?;
        let service = self.managed_service()?.ok_or("conn.host_station_missing")?;
        let process = self.manager.process(&service)?.ok_or(UNAVAILABLE)?;
        let previous = self.release(&process.binary).ok_or(IDENTITY)?;
        let at = self.endpoint(&process)?;
        let root = self.opt.join("conn-server");
        let current = root.join("current");
        let old = fs::read_link(&current).map_err(|_| UNAVAILABLE)?;
        let sha = &pin.identity.sha256;
        let expected = root.join(sha).join("conn-server");
        if process.needs_reload || !healthy(&service, at) {
            return Err(PROBE);
        }
        if process.binary == expected {
            return Ok(());
        }
        if matches!(previous.split('-').next(), Some("0.7.3" | "0.7.5")) {
            return Err("conn.host_station_unsupported");
        }
        // The role lock serializes staging. Use one host-only slot even on nodes
        // that never run Instance cache collection. Fetch verifies any existing
        // file against this pin before reuse and replaces it atomically.
        let archive = self.pending.with_file_name("host-station.tar.gz");
        roles::runner::fetch_station(
            self.opt,
            sha,
            sha,
            pin.identity.bytes,
            Some(&pin.url),
            &archive,
        )
        .map_err(|_| "conn.host_station_fetch_failed")?;
        runtime::station::install_into(Path::new(&self.root), &root, sha, &archive)
            .map_err(|_| "conn.host_station_stage_failed")?;
        if let Err(error) = fs::remove_file(&archive)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!("could not remove staged standalone Station archive");
        }

        // Downloads may take minutes. Authenticate against the original process
        // immediately before publication and re-check its identity after logout.
        if self.manager.process(&service)?.as_ref() != Some(&process) {
            return Err(PROBE);
        }
        self.idle(&service, &process, at)?;
        if fs::read_link(&current).as_ref().ok() != Some(&old) {
            return Err(PROBE);
        }
        replace_link(&current, Path::new(sha)).map_err(|_| "conn.host_station_link_failed")?;
        let attempt = self
            .manager
            .control(&service, &["try-restart", SYSTEMD_UNIT])
            .map_err(|_| "conn.host_station_restart_failed")
            .and_then(|_| self.verify(&service, &process, &expected, at));
        if let Err(failure) = attempt {
            replace_link(&current, &old).map_err(|_| ROLLBACK)?;
            // try-restart would silently leave a failed unit down.
            self.manager
                .control(&service, &["restart", SYSTEMD_UNIT])
                .map_err(|_| ROLLBACK)?;
            self.verify(&service, &process, &process.binary, at)
                .map_err(|_| ROLLBACK)?;
            return Err(failure);
        }
        self.prune_stations(&root, sha, previous);
        Ok(())
    }

    fn verify(
        &self,
        service: &Station,
        old: &Process,
        expected: &Path,
        at: SocketAddrV4,
    ) -> Result<(), &'static str> {
        let deadline = Instant::now() + self.manager.startup_timeout();
        loop {
            let next = self
                .manager
                .process(service)
                .map_err(|_| IDENTITY)?
                .ok_or("conn.host_station_start_failed")?;
            if next.pid == old.pid
                || next.binary != expected
                || next.bind != old.bind
                || next.path != old.path
                || next.shell != old.shell
                || next.original_shell != old.original_shell
                || next.needs_reload
                || self.endpoint(&next) != Ok(at)
            {
                return Err(IDENTITY);
            }
            if healthy(service, at) {
                return if self
                    .manager
                    .process(service)
                    .map_err(|_| IDENTITY)?
                    .as_ref()
                    == Some(&next)
                {
                    Ok(())
                } else {
                    Err(IDENTITY)
                };
            }
            if Instant::now() >= deadline {
                return Err(HEALTH);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    // Only collect digest directories. Leave the installer tree, the rollback
    // release and anything still referenced by a running process intact.
    fn prune_stations(&self, root: &Path, active: &str, previous: &str) {
        let Ok(paths) = roles::proc_paths(&self.inspect.proc_root, root) else {
            return;
        };
        let Ok(entries) = fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
                continue;
            };
            if name != active
                && name != previous
                && orbit_proto::station::is_valid_sha256(name)
                && runtime::station::is_installed(&path)
                && !paths.iter().any(|p| Path::new(p).starts_with(&path))
                && fs::remove_dir_all(&path).is_err()
            {
                tracing::warn!("could not prune inactive standalone Station");
            }
        }
    }
}
