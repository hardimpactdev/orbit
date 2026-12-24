//! Adoption of an existing standalone systemd service under the role lock.
//! The Instance runtime shares the archive cache only.
use super::*;
use orbit_proto::station::{HostStationObservation, HostStationOutcome as Outcome, StationPin};

const RESTART: &str = "conn.host_station_restart_failed";
const IDENTITY: &str = "conn.host_station_identity_failed";
const HEALTH: &str = "conn.host_station_health_failed";
const ROLLBACK: &str = "conn.host_station_rollback_failed";
const UNVERIFIED: &str = "conn.host_station_unverified";

// Legacy installs predate archive digests and the standalone installer.
fn verified(process: &Process, id: &str) -> bool {
    !orbit_proto::station::is_valid_sha256(id)
        || process
            .executable
            .parent()
            .is_some_and(|dir| runtime::station::managed(dir, id))
}

fn healthy(at: SocketAddrV4, service: &Station) -> bool {
    conn_guest::environment(at).is_ok_and(|env| env.id == service.station.environment_id)
        && conn_guest::http(at, "GET", "/health", None, None).is_ok_and(|(status, body)| {
            status == 200
                && serde_json::from_str::<serde_json::Value>(&body)
                    .is_ok_and(|v| v["status"] == "ok" && v["server"] == "conn-server")
        })
}

fn replace_link(current: &Path, target: &Path) -> Result<(), &'static str> {
    let scratch = current.with_file_name(format!(".current-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &scratch).map_err(|_| UNAVAILABLE)?;
    fs::rename(&scratch, current).map_err(|_| {
        let _ = fs::remove_file(scratch);
        UNAVAILABLE
    })
}

impl Host<'_> {
    fn standalone(&self) -> Result<Option<Station>, &'static str> {
        if Target::native() != Some(Target::LinuxX64) {
            return Ok(None);
        }
        let expected = self.opt.join("conn-server/current/conn-server");
        Ok(discover(self.host)?.filter(|s| s.station.binary == expected))
    }

    fn release(&self, process: &Process) -> Option<String> {
        let dir = process.executable.parent()?;
        let root = self.opt.join("conn-server");
        if process.executable.file_name()? != "conn-server"
            || !(dir.parent()? == root || dir.parent()? == root.join("releases"))
        {
            return None;
        }
        let id = dir.file_name()?.to_str()?;
        let valid = runtime::station::is_station_id(id)
            || id.split_once("-station-").is_some_and(|(version, sha)| {
                runtime::station::is_semver_release(version)
                    && (12..=40).contains(&sha.len())
                    && sha.bytes().all(|c| c.is_ascii_hexdigit())
            });
        valid.then(|| id.to_owned())
    }

    fn outcome_path(&self) -> PathBuf {
        self.pending.with_file_name("host-station.outcome")
    }

    pub(super) fn verified_release(&self, process: &Process) -> Result<String, &'static str> {
        let id = self.release(process).ok_or(UNAVAILABLE)?;
        if !verified(process, &id) {
            return Err(UNVERIFIED);
        }
        Ok(id)
    }

    // Provider refresh publishes and reloads the drop-in before testing for
    // idle. Both the candidate and a rollback will inherit that same change.
    fn restart_expectations(
        &self,
        service: &Station,
        mut running: Process,
    ) -> Result<Process, &'static str> {
        let (config, dropin, contents) = self.provider_paths(service);
        match fs::read(dropin) {
            Ok(data) if data == contents.as_bytes() => {
                let expected = self.login(service, Some(&running))?;
                if fs::read(config).map_err(|_| UNAVAILABLE)? != expected.render().as_bytes() {
                    return Err(UNAVAILABLE);
                }
                running.path = expected.path;
                running.shell = expected.shell;
                running.original_shell = Some(expected.original_shell);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(UNAVAILABLE),
        }
        Ok(running)
    }

    pub(crate) fn observe_station(&self) -> Option<HostStationObservation> {
        let mut report = HostStationObservation {
            active: None,
            healthy: false,
            outcome: Outcome::Unknown,
        };
        let service = match self.standalone() {
            Ok(service) => service?,
            Err(_) => return Some(report),
        };
        let outcome = match fs::read(self.outcome_path()) {
            Ok(bytes) if bytes == b"deferred" => Outcome::Deferred,
            Ok(bytes) if bytes == b"failed" => Outcome::Failed,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Outcome::Ready,
            _ => Outcome::Unknown,
        };
        match self.manager.process(&service) {
            Ok(Some(process)) => {
                report.active = self.release(&process);
                if let Some(id) = report.active.as_deref()
                    && !process.needs_reload
                    && self
                        .endpoint(&process)
                        .is_ok_and(|at| healthy(at, &service))
                    && self.process(&service).ok().flatten().as_ref() == Some(&process)
                {
                    report.healthy = true;
                    report.outcome = if verified(&process, id) {
                        outcome
                    } else {
                        Outcome::Unverified
                    };
                }
            }
            Ok(None) if outcome == Outcome::Failed => report.outcome = Outcome::Failed,
            Ok(None) => report.outcome = Outcome::Inactive,
            Err(_) => {}
        }
        Some(report)
    }

    pub(in crate::executor) fn reconcile_station(
        &self,
        pin: &StationPin,
    ) -> Result<(), &'static str> {
        let result = self.adopt(pin);
        let path = self.outcome_path();
        match result {
            Ok(()) => match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(UNAVAILABLE),
            },
            Err(code) => {
                let outcome = if code == BUSY { "deferred" } else { "failed" };
                orbit_atomic_file::publish_file_if_changed(&path, outcome.as_bytes(), 0o600)
                    .map_err(|_| UNAVAILABLE)?;
                Err(code)
            }
        }
    }

    fn adopt(&self, pin: &StationPin) -> Result<(), &'static str> {
        pin.validate()
            .map_err(|_| "conn.host_station_invalid_pin")?;
        let service = self.standalone()?.ok_or("conn.host_station_missing")?;
        let root = self.opt.join("conn-server");
        let meta = fs::symlink_metadata(&root).map_err(|_| UNAVAILABLE)?;
        if !meta.is_dir()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o022 != 0
        {
            return Err(UNAVAILABLE);
        }
        let current = root.join("current");
        let previous = fs::read_link(&current).map_err(|_| UNAVAILABLE)?;
        let before = self.process(&service)?.ok_or(UNAVAILABLE)?;
        let old = self.verified_release(&before)?;
        if before.needs_reload || matches!(old.split('-').next(), Some("0.7.3" | "0.7.5")) {
            return Err(UNAVAILABLE);
        }
        let at = self.endpoint(&before)?;
        let id = &pin.identity.sha256;
        if old == *id {
            return if healthy(at, &service) && self.process(&service)? == Some(before) {
                Ok(())
            } else {
                Err(HEALTH)
            };
        }
        let archive = Path::new(&self.cache).join(id);
        roles::runner::fetch_station(
            &self.opt,
            id,
            id,
            pin.identity.bytes,
            Some(&pin.url),
            &archive,
        )
        .map_err(|_| "conn.host_station_download_failed")?;
        runtime::station::install_standalone(&self.opt, id, &archive)
            .map_err(|_| "conn.host_station_stage_failed")?;

        // Take the idle snapshot after potentially slow staging. No catalog RPC
        // is needed on the old build. A new turn can race this snapshot.
        if !healthy(at, &service) {
            return Err(UNAVAILABLE);
        }
        self.idle(&service, &before, at)?;
        let expected = self.restart_expectations(&service, before)?;
        if !runtime::station::managed(&root.join(id), id) {
            return Err(UNVERIFIED);
        }
        if fs::read_link(&current).as_ref().ok() != Some(&previous) {
            return Err(BUSY);
        }
        replace_link(&current, Path::new(id))?;
        let candidate = root.join(id).join("conn-server");
        if let Err(failure) = self.restart(&service, &expected, at, &candidate, "try-restart") {
            replace_link(&current, &previous).map_err(|_| ROLLBACK)?;
            // try-restart would silently skip a unit that failed to start.
            self.restart(&service, &expected, at, &expected.executable, "restart")
                .map_err(|_| ROLLBACK)?;
            return Err(failure);
        }

        // Never retire an unowned release, the rollback target or a release
        // still in use by a process (including an SDK helper).
        if let Ok(live) = roles::proc_paths(&self.inspect.proc_root, &root)
            && let Ok(entries) = fs::read_dir(&root)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(name) = name.to_str()
                    && name != id
                    && name != old
                    && orbit_proto::station::is_valid_sha256(name)
                    && !live
                        .iter()
                        .any(|path| Path::new(path).starts_with(entry.path()))
                    && runtime::station::managed(&entry.path(), name)
                {
                    fs::remove_dir_all(entry.path())
                        .map_err(|_| "conn.host_station_prune_failed")?;
                }
            }
        }
        Ok(())
    }

    fn restart(
        &self,
        service: &Station,
        before: &Process,
        at: SocketAddrV4,
        expected: &Path,
        verb: &str,
    ) -> Result<(), &'static str> {
        self.manager
            .control(service, &[verb, SYSTEMD_UNIT])
            .map_err(|_| RESTART)?;
        let deadline = std::time::Instant::now() + self.startup_timeout;
        loop {
            let next = self
                .process(service)
                .map_err(|_| IDENTITY)?
                .ok_or(RESTART)?;
            if next.pid == before.pid
                || next.executable != expected
                || next.listener != before.listener
                || next.path != before.path
                || next.shell != before.shell
                || next.original_shell != before.original_shell
                || next.needs_reload
            {
                return Err(IDENTITY);
            }
            // The new PID may still be binding its implicit port. Never
            // accept a health reply from a different owner of the old port.
            if self.endpoint(&next) == Ok(at) && healthy(at, service) {
                self.verified_release(&next)?;
                return if self.process(service).map_err(|_| IDENTITY)? == Some(next) {
                    Ok(())
                } else {
                    Err(IDENTITY)
                };
            }
            if std::time::Instant::now() >= deadline {
                return Err(HEALTH);
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
}
