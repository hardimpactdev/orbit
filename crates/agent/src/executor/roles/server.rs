//! One of Orbit's own servers on this node, private DNS (`orbit-dns`) or the message bus (`orbit-bus`): its build, which the
//! Hub pins, and its systemd unit. Each build has a folder of its own, and the unit runs the one `current` points at.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use orbit_proto::server_binary::BinaryPin;

use super::{check, runner};

/// The largest build accepted.
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;

/// A server's build and unit.
pub struct Build {
    /// The binary's name, such as `orbit-dns`.
    name: &'static str,
    unit: String,
    unit_file: String,
    unit_content: String,
    versions: PathBuf,
    current: PathBuf,
    /// Where [`Self::current`] pointed before [`Self::stage`] moved it, for [`Self::revert`].
    previous: Option<Option<PathBuf>>,
}

impl Build {
    /// The server `name` whose `unit` file holds `unit_content` and whose builds are in the folder `versions`.
    pub fn new(name: &'static str, unit: String, unit_content: String, versions: String) -> Self {
        let versions = PathBuf::from(versions);
        Self {
            name,
            unit_file: check::unit_file(&unit),
            unit,
            unit_content,
            current: versions.join("current"),
            versions,
            previous: None,
        }
    }

    pub fn unit(&self) -> &str {
        &self.unit
    }

    /// Downloads, checks and links the pinned build and writes the unit. Answers whether anything changed. Nothing that
    /// serves changes before this succeeds.
    pub fn stage(&mut self, pin: &BinaryPin) -> Result<bool, String> {
        let name = self.name;
        let binary = self.versions.join(&pin.commit).join(name);
        let mut changed = self.download(pin, &binary)?;
        let version = runner::command(&[&binary.to_string_lossy(), "--version"])
            .map_err(|e| format!("{name} --version: {e}"))?;
        if !version.trim_start().starts_with(name) {
            return Err(format!("{name} --version answered {:?}", version.trim()));
        }
        let target = PathBuf::from(&pin.commit);
        let linked = fs::read_link(&self.current).ok();
        if linked.as_deref() != Some(target.as_path()) {
            relink(&self.current, &target)?;
            self.previous = Some(linked);
            changed = true;
        }
        Ok(self.write_unit()? || changed)
    }

    /// Writes the unit file unless it holds the same text. Answers whether it changed.
    pub fn write_unit(&self) -> Result<bool, String> {
        if fs::read(&self.unit_file).ok().as_deref() == Some(self.unit_content.as_bytes()) {
            return Ok(false);
        }
        let mode = orbit_host::FileMode {
            owner: None,
            mode: 0o644,
        };
        orbit_host::file_publish(
            Path::new(&self.unit_file),
            self.unit_content.as_bytes(),
            mode,
        )
        .map_err(|e| format!("write {}: {e}", self.unit_file))?;
        systemctl(&["daemon-reload"])?;
        Ok(true)
    }

    /// Whether [`Self::stage`] linked another build.
    pub fn moved(&self) -> bool {
        self.previous.is_some()
    }

    /// Whether a build is linked.
    pub fn linked(&self) -> bool {
        self.current.join(self.name).is_file()
    }

    /// Whether a build is linked and the unit file is written.
    pub fn staged(&self) -> bool {
        Path::new(&self.unit_file).exists() && self.linked()
    }

    /// Starts the unit at every boot.
    pub fn enable(&self) -> Result<(), String> {
        systemctl(&["enable", "--", &self.unit])
    }

    /// Enables the unit and (re)starts it.
    pub fn start(&self) -> Result<(), String> {
        self.enable()?;
        systemctl(&["restart", "--", &self.unit])
    }

    /// Undoes a failed start: puts back the build [`Self::stage`] replaced and restarts it, or, with none, stops and
    /// disables the unit. Answers whether a previous build runs again.
    pub fn revert(&mut self) -> Result<bool, String> {
        match self.previous.take() {
            Some(Some(target)) => {
                relink(&self.current, &target)?;
                systemctl(&["restart", "--", &self.unit]).map(|()| true)
            }
            Some(None) => {
                let stopped = systemctl(&["disable", "--now", "--", &self.unit]);
                match fs::remove_file(&self.current) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("remove {}: {e}", self.current.display())),
                }
                stopped.map(|()| false)
            }
            None => systemctl(&["disable", "--now", "--", &self.unit]).map(|()| false),
        }
    }

    /// Stops and disables the unit for good; the build link stays as it is.
    pub fn retire(&self) -> Result<(), String> {
        if !Path::new(&self.unit_file).exists() {
            // Never installed, or already removed.
            return Ok(());
        }
        systemctl(&["disable", "--now", "--", &self.unit])
    }

    /// Whether the unit is active.
    pub fn active(&self) -> bool {
        systemctl(&["is-active", "--quiet", "--", &self.unit]).is_ok()
    }

    /// Whether the unit's process is gone: inactive, with no main process.
    pub fn exited(&self) -> bool {
        let show = [
            "systemctl",
            "show",
            "-p",
            "MainPID",
            "--value",
            "--",
            &self.unit,
        ];
        let no_process = runner::command(&show).map_or(true, |pid| {
            pid.trim().parse::<u32>().is_ok_and(|pid| pid == 0)
        });
        no_process && !self.active()
    }

    /// The unit's main process.
    pub fn main_pid(&self) -> Option<u32> {
        let show = [
            "systemctl",
            "show",
            "-p",
            "MainPID",
            "--value",
            "--",
            &self.unit,
        ];
        let pid = runner::command(&show).ok()?;
        pid.trim().parse().ok().filter(|pid| *pid != 0)
    }

    /// Whether the unit's main process holds a UDP socket on `port`, and with `tcp` a TCP listener too.
    pub fn owns_port(&self, port: u16, tcp: bool) -> bool {
        let Some(pid) = self.main_pid() else {
            return false;
        };
        let sockets = socket_inodes(Path::new(&format!("/proc/{pid}/fd")));
        let table =
            |name: &str| fs::read_to_string(format!("/proc/{pid}/net/{name}")).unwrap_or_default();
        holds_port(&sockets, &[table("udp"), table("udp6")], port, false)
            && (!tcp || holds_port(&sockets, &[table("tcp"), table("tcp6")], port, true))
    }

    /// Downloads the pinned build to `binary` unless it is there with the pinned digest; answers whether it downloaded.
    /// Errors never carry the grant URL.
    fn download(&self, pin: &BinaryPin, binary: &Path) -> Result<bool, String> {
        use orbit_agent_tools::agent_install::runtime::sha256_file;
        use orbit_host::download::{Download, Transport};
        use std::os::unix::fs::PermissionsExt;

        let (name, versions) = (self.name, &self.versions);
        if sha256_file(binary).is_ok_and(|found| found == pin.sha256) {
            return Ok(false);
        }
        fs::create_dir_all(versions).map_err(|e| format!("create {}: {e}", versions.display()))?;
        let part = versions.join(format!(".download-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            orbit_host::download::fetch(
                &Download {
                    url: &pin.url,
                    timeout: Duration::from_secs(300),
                    max_bytes: MAX_BINARY_BYTES,
                    transport: Transport::Https,
                },
                &part,
            )
            .map_err(|e| format!("download {name}: {}", orbit_redact::redact_credentials(&e)))?;
            let found = sha256_file(&part).map_err(|e| format!("read {name}: {e}"))?;
            if found != pin.sha256 {
                return Err(format!("downloaded {name} checksum mismatch"));
            }
            fs::set_permissions(&part, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("set {name} mode: {e}"))?;
            let folder = binary
                .parent()
                .ok_or_else(|| format!("{name} has no folder"))?;
            fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
            fs::rename(&part, binary).map_err(|e| format!("publish {name}: {e}"))?;
            Ok(true)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&part);
        }
        result
    }
}

/// Points `link` at `target` through a new link and a rename, so it never goes missing.
fn relink(link: &Path, target: &Path) -> Result<(), String> {
    let folder = link.parent().ok_or("link has no folder")?;
    let next = folder.join(format!(".current-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &next)
        .and_then(|()| fs::rename(&next, link))
        .map_err(|e| {
            let _ = fs::remove_file(&next);
            format!("link {}: {e}", link.display())
        })
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let mut argv = vec!["systemctl"];
    argv.extend_from_slice(args);
    runner::command(&argv).map(drop)
}

/// The inodes of the sockets in a process's `fd` folder (`socket:[<inode>]` links).
pub(super) fn socket_inodes(fds: &Path) -> BTreeSet<u64> {
    let Ok(entries) = fs::read_dir(fds) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|target| {
            target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect()
}

/// Whether `sockets` holds a socket on `port` in `tables`, read in `/proc/net/{tcp,tcp6,udp,udp6}` form; with `listening`
/// only a TCP listener counts.
fn holds_port(sockets: &BTreeSet<u64>, tables: &[String], port: u16, listening: bool) -> bool {
    tables
        .iter()
        .flat_map(|table| table.lines().skip(1))
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let local_port = fields.get(1)?.rsplit_once(':')?.1;
            let local_port = u16::from_str_radix(local_port, 16).ok()?;
            let state = *fields.get(3)?;
            let inode: u64 = fields.get(9)?.parse().ok()?;
            (local_port == port && (!listening || state == "0A")).then_some(inode)
        })
        .any(|inode| sockets.contains(&inode))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_ownership_reads_the_processes_sockets_in_proc_net() {
        let header = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode";
        let tcp = [format!(
            "{header}\n   0: 0100007F:0035 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 111 1\n   1: 0100007F:0035 0200007F:C001 06 00000000:00000000 00:00000000 00000000     0        0 112 1\n"
        )];
        let udp = [format!(
            "{header}\n 100: 0100007F:0035 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 222 2\n"
        )];
        let both: BTreeSet<u64> = [111, 222].into();
        assert!(holds_port(&both, &tcp, 53, true) && holds_port(&both, &udp, 53, false));
        assert!(!holds_port(&both, &tcp, 5353, true) && !holds_port(&both, &udp, 5353, false));
        // A TIME_WAIT connection is no listener, and a process without the UDP socket does not own the port.
        assert!(!holds_port(&[112, 222].into(), &tcp, 53, true));
        assert!(!holds_port(&[111].into(), &udp, 53, false));
        assert!(!holds_port(&both, &[String::new()], 53, false));

        let fds = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("socket:[111]", fds.path().join("3")).unwrap();
        std::os::unix::fs::symlink("/dev/null", fds.path().join("4")).unwrap();
        std::os::unix::fs::symlink("socket:[222]", fds.path().join("5")).unwrap();
        assert_eq!(socket_inodes(fds.path()), both);
    }
}
