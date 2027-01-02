//! A machine with a fake systemd for the tests of the library and of the agent, which includes this file. The fake reads
//! the unit from the disk as systemd does, makes the folders the unit asks for, and listens in place of Rex. It knows no
//! unit but `orbit-rex.service`: a call for another one fails the test.

#![allow(dead_code)]

use std::{
    collections::BTreeMap,
    fs,
    os::unix::{
        fs::{MetadataExt as _, PermissionsExt as _, chown},
        net::UnixListener,
    },
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

const UNIT: &str = "orbit-rex.service";

#[derive(Clone)]
pub(crate) struct Machine(Arc<Inner>);

struct Inner {
    dir: tempfile::TempDir,
    systemd: Mutex<Systemd>,
}

#[derive(Default)]
struct Systemd {
    /// Every command but `show`.
    calls: Vec<String>,
    shows: usize,
    /// The unit as systemd last read it.
    loaded: Option<String>,
    /// The unit that runs, and its socket.
    running: Option<(String, UnixListener)>,
    starts: usize,
    failed: bool,
    /// The command that fails next, and what it prints.
    fails: Option<(&'static str, &'static str)>,
    /// Rex starts but never listens.
    deaf: bool,
    accounts: BTreeMap<&'static str, u32>,
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl Machine {
    /// Has Rex and the accounts `orbit` and `ann`, both with the uid of the tests, and `toor`, which is root.
    pub(crate) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for folder in ["etc/systemd/system", "run", "var/lib", "usr/bin"] {
            fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        let uid = fs::metadata(dir.path()).unwrap().uid();
        let systemd = Systemd {
            accounts: [("orbit", uid.max(1)), ("ann", uid.max(1)), ("toor", 0)].into(),
            ..Systemd::default()
        };
        let machine = Self(Arc::new(Inner {
            dir,
            systemd: Mutex::new(systemd),
        }));
        machine.install_rex();
        machine
    }

    fn systemd(&self) -> MutexGuard<'_, Systemd> {
        self.0.systemd.lock().unwrap()
    }

    pub(crate) fn root(&self) -> PathBuf {
        self.0.dir.path().into()
    }

    pub(crate) fn at(&self, path: &str) -> PathBuf {
        self.0.dir.path().join(path.trim_start_matches('/'))
    }

    pub(crate) fn unit_file(&self) -> PathBuf {
        self.at("/etc/systemd/system").join(UNIT)
    }

    pub(crate) fn socket(&self) -> PathBuf {
        self.at("/run/orbit-rex/server.sock")
    }

    pub(crate) fn install_rex(&self) {
        let rex = self.at("/usr/bin/rex");
        fs::write(&rex, "").unwrap();
        mode(&rex, 0o755);
    }

    pub(crate) fn uninstall_rex(&self) {
        fs::remove_file(self.at("/usr/bin/rex")).unwrap();
    }

    pub(crate) fn uid(&self, name: &str) -> Option<u32> {
        self.systemd().accounts.get(name).copied()
    }

    /// `name` is another account from now on.
    pub(crate) fn set_uid(&self, name: &'static str, uid: u32) {
        self.systemd().accounts.insert(name, uid);
    }

    /// The next `verb` fails and prints `why`.
    pub(crate) fn fail(&self, verb: &'static str, why: &'static str) {
        self.systemd().fails = Some((verb, why));
    }

    pub(crate) fn set_deaf(&self, deaf: bool) {
        self.systemd().deaf = deaf;
    }

    /// Rex ended by itself.
    pub(crate) fn crash(&self) {
        let mut systemd = self.systemd();
        systemd.running = None;
        systemd.failed = true;
        fs::remove_dir_all(self.at("/run/orbit-rex")).unwrap();
    }

    /// What changed systemd since the last look.
    pub(crate) fn calls(&self) -> Vec<String> {
        std::mem::take(&mut self.systemd().calls)
    }

    pub(crate) fn shows(&self) -> usize {
        self.systemd().shows
    }

    pub(crate) fn starts(&self) -> usize {
        self.systemd().starts
    }

    /// The unit that runs now.
    pub(crate) fn running(&self) -> Option<String> {
        let systemd = self.systemd();
        systemd.running.as_ref().map(|(unit, _)| unit.clone())
    }

    /// Rex's end of the oldest connection nobody took yet.
    pub(crate) fn accept(&self) -> std::os::unix::net::UnixStream {
        let listener = {
            let systemd = self.systemd();
            systemd.running.as_ref().unwrap().1.try_clone().unwrap()
        };
        listener.set_nonblocking(true).unwrap();
        for _ in 0..500 {
            if let Ok((rex, _)) = listener.accept() {
                rex.set_nonblocking(false).unwrap();
                rex.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                return rex;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("nobody connected to Rex");
    }

    pub(crate) fn systemctl(&self, args: &[&str]) -> Result<String, String> {
        let verb = args[0];
        match args {
            ["daemon-reload"] | ["start" | "stop" | "disable" | "reset-failed", "--", UNIT] => {
                self.systemd().calls.push(verb.to_owned());
            }
            ["show", _, "--", UNIT] => self.systemd().shows += 1,
            _ => panic!("systemctl {args:?}"),
        }
        let mut systemd = self.systemd();
        if systemd.fails.is_some_and(|(fails, _)| fails == verb) {
            return Err(systemd.fails.take().unwrap().1.to_owned());
        }
        let on_disk = fs::read_to_string(self.unit_file()).ok();
        match verb {
            "show" => {
                if systemd.loaded.is_none() {
                    systemd.loaded.clone_from(&on_disk);
                }
                let active = match (&systemd.running, systemd.failed) {
                    (Some(_), _) => "active",
                    (None, true) => "failed",
                    (None, false) => "inactive",
                };
                let is_known = systemd.loaded.is_some() || active != "inactive";
                Ok(format!(
                    "LoadState={}\nActiveState={active}\nNeedDaemonReload={}\n",
                    if is_known { "loaded" } else { "not-found" },
                    if systemd.loaded == on_disk {
                        "no"
                    } else {
                        "yes"
                    },
                ))
            }
            "daemon-reload" => {
                systemd.loaded = on_disk;
                Ok(String::new())
            }
            "start" => {
                if systemd.running.is_none() {
                    let unit = systemd.loaded.clone().ok_or("Unit not found.")?;
                    let listener = self.run(&unit, &systemd);
                    systemd.running = Some((unit, listener));
                    systemd.starts += 1;
                    systemd.failed = false;
                }
                Ok(String::new())
            }
            "stop" => {
                if systemd.running.take().is_some() {
                    fs::remove_dir_all(self.at("/run/orbit-rex")).unwrap();
                }
                Ok(String::new())
            }
            "disable" if on_disk.is_none() => Err("Unit does not exist.".into()),
            "reset-failed" => {
                systemd.failed = false;
                Ok(String::new())
            }
            _ => Ok(String::new()),
        }
    }

    /// Makes the folders of `unit` and listens where its command says.
    fn run(&self, unit: &str, systemd: &Systemd) -> UnixListener {
        let value = |name: &str| {
            let mut lines = unit.lines();
            let found = lines.find_map(|line| line.strip_prefix(name)?.strip_prefix('='));
            found.unwrap_or_else(|| panic!("no {name}"))
        };
        for (under, folder) in [("/run", "RuntimeDirectory"), ("/var/lib", "StateDirectory")] {
            let path = self.at(under).join(value(folder));
            fs::create_dir_all(&path).unwrap();
            let bits = u32::from_str_radix(value(&format!("{folder}Mode")), 8).unwrap();
            mode(&path, bits);
        }
        let words: Vec<_> = value("ExecStart").split(' ').collect();
        let after = |flag: &str| {
            let at = words.iter().position(|word| *word == flag).unwrap();
            words[at + 1]
        };
        let socket = self.at(after("--listen").strip_prefix("unix://").unwrap());
        if systemd.deaf {
            let elsewhere = self.at("/run/elsewhere.sock");
            let listener = UnixListener::bind(&elsewhere).unwrap();
            fs::remove_file(elsewhere).unwrap();
            return listener;
        }
        let listener = UnixListener::bind(&socket).unwrap();
        let bits = u32::from_str_radix(after("--socket-mode"), 8).unwrap();
        mode(&socket, bits);
        if fs::metadata(&socket).unwrap().uid() == 0 {
            // The tests run as root, which may give the socket to Rex's account.
            chown(&socket, Some(systemd.accounts[value("User")]), None).unwrap();
        }
        listener
    }
}
