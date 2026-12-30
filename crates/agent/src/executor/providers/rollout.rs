//! Adoption of an existing standalone systemd service under the role lock.
//! The Instance runtime shares the archive cache only.
use super::*;
use orbit_proto::conn_server::{
    ConnServerPin, HostConnServerObservation, HostConnServerOutcome as Outcome,
};

const HEALTH: &str = "conn.host_conn_server_health_failed";
const ROLLBACK: &str = "conn.host_conn_server_rollback_failed";
const UNVERIFIED: &str = "conn.host_conn_server_unverified";

// Legacy installs predate archive digests and the standalone installer.
fn verified(process: &Process, id: &str) -> bool {
    !orbit_proto::conn_server::is_valid_sha256(id)
        || process
            .executable
            .parent()
            .is_some_and(|dir| runtime::conn_server::managed(dir, id))
}

fn reports_health(at: SocketAddrV4) -> bool {
    conn_guest::answers(at)
        .inspect_err(|reason| tracing::warn!(reason, "host Conn Server health check failed"))
        .is_ok()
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
    /// Whether `process`, which runs the service's own program, holds the port and answers there as a healthy Conn
    /// Server. This costs no session, so every observation can ask it.
    fn healthy(&self, process: &Process, at: SocketAddrV4) -> bool {
        if !self.listens(process) {
            tracing::warn!(
                reason = "port ownership unverified",
                "host Conn Server health check failed"
            );
            return false;
        }
        reports_health(at)
    }

    fn standalone(&self) -> Result<Option<ConnServer>, &'static str> {
        if !Target::native().is_some_and(Target::is_linux) {
            return Ok(None);
        }
        let expected = self.opt.join("conn-server/current/conn-server");
        Ok(discover(self.host)?.filter(|s| s.conn_server.binary == expected))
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
        // The second form is a folder on disk from before releases were named by digest. A host may still run
        // one: it must be recognized to be replaced. Nothing installs one now.
        let valid = runtime::conn_server::is_conn_server_id(id)
            || id.split_once("-station-").is_some_and(|(version, sha)| {
                runtime::conn_server::is_semver_release(version)
                    && (12..=40).contains(&sha.len())
                    && sha.bytes().all(|c| c.is_ascii_hexdigit())
            });
        valid.then(|| id.to_owned())
    }

    fn outcome_path(&self) -> PathBuf {
        self.pending.with_file_name("host-conn-server.outcome")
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
        service: &ConnServer,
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

    pub(crate) fn observe_conn_server(&self) -> Option<HostConnServerObservation> {
        let mut report = HostConnServerObservation {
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
                        .is_ok_and(|at| self.healthy(&process, at))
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

    pub(in crate::executor) fn reconcile_conn_server(
        &self,
        pin: &ConnServerPin,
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
                let outcome = if defers(code) { "deferred" } else { "failed" };
                orbit_atomic_file::publish_file_if_changed(&path, outcome.as_bytes(), 0o600)
                    .map_err(|_| UNAVAILABLE)?;
                Err(code)
            }
        }
    }

    fn adopt(&self, pin: &ConnServerPin) -> Result<(), &'static str> {
        pin.validate()
            .map_err(|_| "conn.host_conn_server_invalid_pin")?;
        let service = self.standalone()?.ok_or("conn.host_conn_server_missing")?;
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
            return if self.healthy(&before, at) && self.process(&service)? == Some(before) {
                Ok(())
            } else {
                Err(HEALTH)
            };
        }
        let archive = Path::new(&self.cache).join(id);
        roles::runner::fetch_conn_server(
            &self.opt,
            id,
            id,
            pin.identity.bytes,
            Some(&pin.url),
            &archive,
        )
        .map_err(|_| "conn.host_conn_server_download_failed")?;
        runtime::conn_server::install_standalone(&self.opt, id, &archive)
            .map_err(|_| "conn.host_conn_server_stage_failed")?;

        // Take the idle snapshot after potentially slow staging. No catalog RPC
        // is needed on the old build. A new turn can race this snapshot.
        if !self.healthy(&before, at) || !serves(at, &service) {
            return Err(UNAVAILABLE);
        }
        self.idle(&service, &before, at)?;
        let expected = self.restart_expectations(&service, before)?;
        if !runtime::conn_server::managed(&root.join(id), id) {
            return Err(UNVERIFIED);
        }
        if fs::read_link(&current).as_ref().ok() != Some(&previous) {
            return Err(CHANGED);
        }
        replace_link(&current, Path::new(id))?;
        let candidate = root.join(id).join("conn-server");
        if let Err(failure) = self.restart(&service, &expected, at, &candidate, "try-restart") {
            let failure = failure.log("upgrade");
            replace_link(&current, &previous).map_err(|_| ROLLBACK)?;
            // try-restart would silently skip a unit that failed to start.
            self.restart(&service, &expected, at, &expected.executable, "restart")
                .map_err(|problem| {
                    problem.log("rollback");
                    ROLLBACK
                })?;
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
                    && orbit_proto::conn_server::is_valid_sha256(name)
                    && !live
                        .iter()
                        .any(|path| Path::new(path).starts_with(entry.path()))
                    && runtime::conn_server::managed(&entry.path(), name)
                {
                    fs::remove_dir_all(entry.path())
                        .map_err(|_| "conn.host_conn_server_prune_failed")?;
                }
            }
        }
        Ok(())
    }

    fn restart(
        &self,
        service: &ConnServer,
        before: &Process,
        at: SocketAddrV4,
        expected: &Path,
        verb: &str,
    ) -> Result<(), Unready> {
        self.manager
            .control(service, &[verb, SYSTEMD_UNIT])
            .map_err(|_| Unready {
                code: RESTART,
                check: "systemctl restart",
            })?;
        self.restarted(service, |next| {
            let same = |met, check| Unready::unless(met, IDENTITY, check);
            same(next.pid != before.pid, "MainPID")?;
            same(next.executable == expected, "program")?;
            same(next.listener == before.listener, "listener")?;
            same(next.path == before.path, "PATH")?;
            same(next.shell == before.shell, "SHELL")?;
            same(
                next.original_shell == before.original_shell,
                "ORBIT_CONN_SHELL",
            )?;
            same(!next.needs_reload, "NeedDaemonReload")?;
            // The new PID may still be binding its port. Never accept a
            // health reply from a different owner of the old port.
            let answers = |met, check| Unready::unless(met, HEALTH, check);
            answers(self.endpoint(next) == Ok(at), "port")?;
            answers(self.listens(next), "port owner")?;
            answers(serves(at, service), "environment ID")?;
            answers(reports_health(at), "health answer")?;
            self.verified_release(next)
                .map(drop)
                .map_err(|code| Unready {
                    code,
                    check: "release",
                })
        })
        .map(drop)
    }
}
