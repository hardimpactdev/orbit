use std::{
    fs,
    io::{self, Cursor, Read as _, Write as _},
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown},
    },
    path::Path,
    time::Duration,
};

use orbit_agent::conn_guest::host::{self, HostStation, HostSystem, RunAs};
use orbit_agent_tools::agent_install::launchd::{Service, parse_print};
use orbit_command::BoundedCommand;
use plist::{Dictionary, Value};
use rustix::fs::{AtFlags, Mode, OFlags, openat, renameat, unlinkat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{BUSY, Outcome, UNAVAILABLE};

#[derive(PartialEq)]
pub(super) struct Job {
    pub station: HostStation,
    domain: String,
    target: String,
    original: Vec<u8>,
}

#[derive(PartialEq)]
pub(super) struct Process {
    pub pid: i32,
    start: (u64, u64),
    path: String,
    shell: String,
    original_shell: Option<String>,
}

impl Process {
    pub fn started(&self) -> Outcome<chrono::DateTime<chrono::Utc>> {
        let (secs, micros) = self.start;
        i64::try_from(secs)
            .ok()
            .zip(u32::try_from(micros * 1000).ok())
            .and_then(|(secs, nanos)| chrono::DateTime::from_timestamp(secs, nanos))
            .ok_or(UNAVAILABLE)
    }
}

#[derive(Deserialize, Serialize)]
struct Restart {
    definitions: [[u8; 32]; 2],
    pid: i32,
    start: (u64, u64),
}

pub(super) struct Plan {
    replacement: Option<Vec<u8>>,
    path: String,
    login: String,
    shell: String,
}

impl Job {
    pub fn discover(host: &dyn HostSystem) -> Outcome<Option<Self>> {
        let mut jobs = host.descriptors();
        let Some(job) = jobs.pop() else {
            return Ok(None);
        };
        if !jobs.is_empty() {
            return Err("conn.host_station_ambiguous");
        }
        let job = job.map_err(|_| UNAVAILABLE)?;
        let station = host::resolve(host, &job).map_err(|_| UNAVAILABLE)?;
        let domain = match job.user {
            RunAs::Owner(_) => format!("gui/{}", station.account.uid),
            RunAs::Named(_) => "system".to_owned(),
        };
        let label = station
            .source
            .file_stem()
            .and_then(|v| v.to_str())
            .filter(|s| host::LAUNCHD_LABELS.contains(s))
            .ok_or(UNAVAILABLE)?;
        let target = format!("{domain}/{label}");
        let meta = fs::symlink_metadata(&station.source).map_err(|_| UNAVAILABLE)?;
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            return Err(UNAVAILABLE);
        }
        let original = fs::read(&station.source).map_err(|_| UNAVAILABLE)?;
        Ok(Some(Self {
            station,
            domain,
            target,
            original,
        }))
    }

    pub(super) fn guest(station: HostStation, label: &str) -> Outcome<Self> {
        let domain = format!("gui/{}", station.account.uid);
        let target = format!("{domain}/{label}");
        let original = fs::read(&station.source).map_err(|_| UNAVAILABLE)?;
        let job = Self {
            station,
            domain,
            target,
            original,
        };
        job.checked_source(&job.original)?;
        Ok(job)
    }

    pub fn plan(&self, root: &Path, process: &Process) -> Outcome<Plan> {
        let mut doc = Value::from_reader(Cursor::new(&self.original)).map_err(|_| UNAVAILABLE)?;
        let saved = doc.clone();
        let dict = doc.as_dictionary_mut().ok_or(UNAVAILABLE)?;
        if dict.get("Label").and_then(Value::as_string)
            != self.target.rsplit_once('/').map(|(_, label)| label)
        {
            return Err(UNAVAILABLE);
        }
        // An explicitly disabled or on-demand job is not guaranteed to
        // return on bootstrap. Leave its existing process alone.
        if dict.get("Disabled").and_then(Value::as_boolean) == Some(true)
            || !["RunAtLoad", "KeepAlive"]
                .iter()
                .any(|key| dict.get(key).and_then(Value::as_boolean) == Some(true))
        {
            return Err(BUSY);
        }
        let bin = root.join("bin").display().to_string();
        let login = root.join("conn-login").display().to_string();
        // A ProgramArguments env wrapper overrides EnvironmentVariables.
        // Keep assignments in their original positions and update both.
        let mut wrapper = None;
        let program = dict.get("Program").and_then(Value::as_string).or_else(|| {
            dict.get("ProgramArguments")?
                .as_array()?
                .first()?
                .as_string()
        });
        if matches!(program, Some("/usr/bin/env" | "env"))
            && let Some(args) = dict
                .get_mut("ProgramArguments")
                .and_then(Value::as_array_mut)
        {
            for arg in args.iter_mut().skip(1) {
                let Some((key, value)) = arg.as_string().and_then(|s| s.split_once('=')) else {
                    break;
                };
                match key {
                    "PATH" => {
                        let updated = first(&bin, value);
                        *arg = Value::String(format!("PATH={updated}"));
                        wrapper = Some(updated);
                    }
                    "SHELL" | "ORBIT_CONN_SHELL" => return Err(UNAVAILABLE),
                    _ => {}
                }
            }
        }
        if !dict.contains_key("EnvironmentVariables") {
            dict.insert(
                "EnvironmentVariables".into(),
                Value::Dictionary(Dictionary::new()),
            );
        }
        let vars = dict
            .get_mut("EnvironmentVariables")
            .and_then(Value::as_dictionary_mut)
            .ok_or(UNAVAILABLE)?;
        let configured = vars
            .get("PATH")
            .and_then(Value::as_string)
            .unwrap_or(&process.path);
        let mut path = first(&bin, configured);
        // Keep entries inherited from the running job as well as additions
        // made to its plist since it was loaded.
        for entry in process.path.split(':').filter(|p| !p.is_empty()) {
            if !path.split(':').any(|p| p == entry) {
                path.push(':');
                path.push_str(entry);
            }
        }
        let shell = vars
            .get("SHELL")
            .and_then(Value::as_string)
            .unwrap_or(&process.shell);
        let shell = if shell == login {
            vars.get("ORBIT_CONN_SHELL")
                .and_then(Value::as_string)
                .or(process.original_shell.as_deref())
                .ok_or(UNAVAILABLE)?
        } else {
            shell
        };
        if !shell.starts_with('/') || shell == login || !Path::new(shell).is_file() {
            return Err(UNAVAILABLE);
        }
        let shell = shell.to_owned();
        vars.insert("PATH".into(), Value::String(path.clone()));
        vars.insert("SHELL".into(), Value::String(login.clone()));
        vars.insert("ORBIT_CONN_SHELL".into(), Value::String(shell.clone()));
        let replacement = if doc != saved {
            let mut output = Vec::new();
            doc.to_writer_xml(&mut output).map_err(|_| UNAVAILABLE)?;
            Some(output)
        } else {
            None
        };
        let path = wrapper.unwrap_or(path);
        Ok(Plan {
            replacement,
            path,
            login,
            shell,
        })
    }
}

fn first(bin: &str, path: &str) -> String {
    std::iter::once(bin)
        .chain(path.split(':').filter(|p| *p != bin))
        .collect::<Vec<_>>()
        .join(":")
}

impl Plan {
    pub fn changed(&self) -> bool {
        self.replacement.is_some()
    }

    pub fn matches(&self, p: &Process) -> bool {
        p.path == self.path
            && p.shell == self.login
            && p.original_shell.as_ref() == Some(&self.shell)
    }

    // The disposable disk is shut down after publication. Only the
    // independent verification clone loads this definition.
    pub(super) fn stage_guest(&self, job: &Job) -> Outcome<()> {
        if let Some(bytes) = &self.replacement {
            let meta = job.checked_source(&job.original)?;
            orbit_atomic_file::publish_file(&job.station.source, bytes, meta.mode() & 0o777)
                .map_err(|_| UNAVAILABLE)?;
        }
        Ok(())
    }

    pub fn adopt(
        &self,
        manager: &dyn Manager,
        job: &Job,
        current: &Process,
        restart: &Path,
    ) -> Outcome<()> {
        let source = &job.station.source;
        let meta = job.checked_source(&job.original)?;
        let publish = |old: &[u8], new: &[u8]| {
            replace_plist(source, &meta, old, new).map_err(|_| UNAVAILABLE)
        };
        let next = self.replacement.as_deref().unwrap_or(&job.original);
        if let Some(bytes) = &self.replacement {
            publish(&job.original, bytes)?;
        }
        // Only this durable intent authorizes loading a missing service.
        // Cover both definitions so an interrupted rollback is recoverable.
        if manager.process(job).as_ref() != Ok(current)
            || manager.enabled(job).is_err()
            || orbit_agent_tools::agent_install::write_json(
                restart,
                &Restart {
                    definitions: [job.identity(&job.original), job.identity(next)],
                    pid: current.pid,
                    start: current.start,
                },
            )
            .is_err()
        {
            if let Some(bytes) = &self.replacement {
                publish(bytes, &job.original)?;
            }
            return Err(BUSY);
        }

        // launchctl can time out or return EINPROGRESS while the job drains.
        // Even a successful bootout can leave a SIGTERMed label registered.
        let _ = manager.bootout(&job.target);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        for poll in 0..=25 {
            if matches!(manager.registration(job), Ok(None)) {
                job.checked_source(next)?;
                manager.enabled(job)?;
                if manager.bootstrap(&job.domain, source).is_ok() {
                    return Ok(());
                }
                // A failed bootstrap may itself have registered the service.
                if manager.registration(job)?.is_some() {
                    return Err(BUSY);
                }
                if let Some(bytes) = &self.replacement {
                    publish(bytes, &job.original)?;
                }
                job.bootstrap_original(manager)?;
                return Err(UNAVAILABLE);
            }
            if poll == 25 || std::time::Instant::now() >= deadline {
                break;
            }
            manager.wait_for_drain();
        }
        // Do not race a late removal. The next pass checks registration
        // before requiring a live process or doing any more adoption work.
        Err(BUSY)
    }
}

impl Job {
    fn checked_source(&self, expected: &[u8]) -> Outcome<fs::Metadata> {
        let source = &self.station.source;
        let meta = fs::symlink_metadata(source).map_err(|_| BUSY)?;
        let owner = if self.domain == "system" {
            crate::macos::host::effective_uid()
        } else {
            self.station.account.uid
        };
        if !meta.is_file()
            || meta.nlink() != 1
            || meta.uid() != owner
            || meta.mode() & 0o022 != 0
            || source.canonicalize().ok().as_ref() != Some(source)
            || fs::read(source).map_err(|_| BUSY)? != expected
        {
            return Err(BUSY);
        }
        Ok(meta)
    }

    fn identity(&self, plist: &[u8]) -> [u8; 32] {
        let mut hash = Sha256::new();
        for field in [
            self.target.as_bytes(),
            self.station.source.as_os_str().as_bytes(),
            self.station.environment_id.as_bytes(),
            plist,
        ] {
            hash.update(field.len().to_le_bytes());
            hash.update(field);
        }
        hash.finalize().into()
    }

    fn bootstrap_original(&self, manager: &dyn Manager) -> Outcome<()> {
        self.checked_source(&self.original)?;
        manager.enabled(self)?;
        manager.bootstrap(&self.domain, &self.station.source)
    }

    pub fn current(&self, manager: &dyn Manager, restart: &Path) -> Outcome<Process> {
        let intent: Restart = match fs::read(restart) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return manager.process(self),
            Err(_) => return Err(BUSY),
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| BUSY)?,
        };
        if manager.registration(self)?.is_none() {
            if !intent.definitions.contains(&self.identity(&self.original)) {
                return Err(BUSY);
            }
            self.bootstrap_original(manager)?;
        }
        // The old instance can still be running when bootout returns.
        // Keep recovery armed until we see a different running generation.
        let process = manager.process(self)?;
        if (process.pid, process.start) != (intent.pid, intent.start) {
            fs::remove_file(restart).map_err(|_| UNAVAILABLE)?;
        }
        Ok(process)
    }
}

// A root agent edits a user's LaunchAgents. Pin the directory descriptor
// through the rename, so replacing a parent with a link cannot redirect a
// privileged write. Refuse concurrent edits, including on rollback.
fn replace_plist(source: &Path, meta: &fs::Metadata, old: &[u8], new: &[u8]) -> io::Result<()> {
    let parent = source.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let name = source.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW_ANY)
        .open(parent)?;
    if dir.metadata()?.uid() != meta.uid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let tmp = format!(".orbit-{}", uuid::Uuid::new_v4());
    let mut file = fs::File::from(openat(
        &dir,
        &tmp,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?);
    let result = (|| {
        file.write_all(new)?;
        fchown(&file, Some(meta.uid()), Some(meta.gid()))?;
        file.set_permissions(fs::Permissions::from_mode(meta.mode() & 0o777))?;
        file.sync_all()?;
        let original = fs::File::from(openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let mut bytes = Vec::new();
        original
            .take(old.len() as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes != old {
            return Err(io::ErrorKind::InvalidData.into());
        }
        renameat(&dir, &tmp, &dir, name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(&dir, &tmp, AtFlags::empty());
    }
    result
}

pub(super) trait Manager {
    /// None means launchd positively identified the label as absent.
    fn registration(&self, job: &Job) -> Outcome<Option<Service>>;
    fn process(&self, job: &Job) -> Outcome<Process> {
        let service = self
            .registration(job)?
            .filter(Service::running)
            .ok_or(BUSY)?;
        let pid = service
            .pid
            .and_then(|pid| i32::try_from(pid).ok())
            .ok_or(BUSY)?;
        inspect(pid, &job.station.binary, job.station.account.uid)
    }
    fn enabled(&self, job: &Job) -> Outcome<()>;
    fn bootout(&self, target: &str) -> Outcome<()>;
    fn bootstrap(&self, domain: &str, path: &Path) -> Outcome<()>;
    fn wait_for_drain(&self) {
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub(super) struct Launchd<'a>(pub &'a Path);

impl Launchd<'_> {
    fn run(&self, args: &[&str]) -> Outcome<orbit_command::Output> {
        let mut cmd = BoundedCommand::new(self.0, Duration::from_secs(30));
        cmd.sensitive().args(args).output_limit(1024 * 1024);
        let output = cmd.run().map_err(|_| UNAVAILABLE)?;
        if output.stdout_truncated || output.stderr_truncated {
            return Err(UNAVAILABLE);
        }
        Ok(output)
    }

    fn control(&self, args: &[&str]) -> Outcome<Zeroizing<String>> {
        let output = self.run(args)?;
        if !output.success() {
            return Err(UNAVAILABLE);
        }
        String::from_utf8(output.stdout)
            .map(Zeroizing::new)
            .map_err(|_| UNAVAILABLE)
    }
}

impl Manager for Launchd<'_> {
    fn registration(&self, job: &Job) -> Outcome<Option<Service>> {
        let output = self.run(&["print", &job.target]).map_err(|_| BUSY)?;
        if !output.success() {
            let (_, label) = job.target.rsplit_once('/').ok_or(BUSY)?;
            if output.code() == Some(113)
                && output.stdout.is_empty()
                && output
                    .stderr_lossy()
                    .contains(&format!("Could not find service \"{label}\" in domain"))
            {
                return Ok(None);
            }
            return Err(BUSY);
        }
        let text = Zeroizing::new(String::from_utf8(output.stdout).map_err(|_| BUSY)?);
        if !text.lines().any(|l| {
            l.strip_prefix("\tpath = ")
                .is_some_and(|p| Path::new(p) == job.station.source)
        }) {
            return Err(BUSY);
        }
        Ok(Some(parse_print(&text)))
    }
    fn enabled(&self, job: &Job) -> Outcome<()> {
        let (domain, label) = job.target.rsplit_once('/').ok_or(BUSY)?;
        let overrides = self
            .control(&["print-disabled", domain])
            .map_err(|_| BUSY)?;
        if !overrides.contains("disabled services = {")
            || overrides.lines().any(|line| {
                line.split_once("=>").is_some_and(|(key, value)| {
                    key.trim().trim_matches('"') == label && value.trim() != "enabled"
                })
            })
        {
            return Err(BUSY);
        }
        Ok(())
    }
    fn bootout(&self, target: &str) -> Outcome<()> {
        self.control(&["bootout", target]).map(|_| ())
    }
    fn bootstrap(&self, domain: &str, path: &Path) -> Outcome<()> {
        self.control(&["bootstrap", domain, path.to_str().ok_or(UNAVAILABLE)?])
            .map(|_| ())
    }
}

// Read only this service's initial environment, without passing any of it to
// ps, launchctl arguments, a log or an error. Re-check the process generation
// after the authenticated idle snapshot and again after the refresh.
pub(super) fn inspect(pid: i32, binary: &Path, uid: u32) -> Outcome<Process> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: proc_pidinfo fills exactly size bytes on success.
    if unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    } != size
    {
        return Err(BUSY);
    }
    // SAFETY: a full proc_bsdinfo was written.
    let info = unsafe { info.assume_init() };
    let mut exe = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: exe is writable for the supplied size.
    let n = unsafe { libc::proc_pidpath(pid, exe.as_mut_ptr().cast(), exe.len() as u32) };
    if info.pbi_uid != uid
        || n <= 0
        || exe[..n as usize]
            != *binary
                .canonicalize()
                .map_err(|_| BUSY)?
                .as_os_str()
                .as_bytes()
    {
        return Err(BUSY);
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut bytes = Zeroizing::new(vec![0u8; 1024 * 1024]);
    let mut len = bytes.len();
    // SAFETY: the three-element MIB and writable buffer live through sysctl.
    if unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            bytes.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    } != 0
    {
        return Err(BUSY);
    }
    let raw = bytes.get(..len).ok_or(BUSY)?;
    let argc = u32::from_ne_bytes(raw.get(..4).ok_or(BUSY)?.try_into().map_err(|_| BUSY)?) as usize;
    let mut fields = raw[4..]
        .split(|b| *b == 0)
        .skip(1)
        .skip_while(|s| s.is_empty())
        .skip(argc);
    let env: Vec<_> = fields.by_ref().take_while(|s| !s.is_empty()).collect();
    let get = |key: &[u8]| {
        env.iter()
            .find_map(|s| s.strip_prefix(key))
            .and_then(|v| std::str::from_utf8(v).ok())
            .map(str::to_owned)
    };
    Ok(Process {
        pid,
        start: (info.pbi_start_tvsec, info.pbi_start_tvusec),
        path: get(b"PATH=").ok_or(BUSY)?,
        shell: get(b"SHELL=").unwrap_or_else(|| "/bin/zsh".into()),
        original_shell: get(b"ORBIT_CONN_SHELL="),
    })
}
