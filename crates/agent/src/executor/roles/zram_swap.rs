//! `orbit-agent zram-swap start <bytes>` and `orbit-agent zram-swap stop`: the `ExecStart` and `ExecStop` of the
//! host `zram-swap.service` that `app-prod` converge installs.
//!
//! Start sizes and formats `/dev/zram0` only when it sizes the device itself, or when it finishes a setup it claimed
//! earlier in this boot. It turns on a device that already holds swap and leaves an active `/dev/zram0` swap alone.
//! Stop turns off and resets only a device this command set up in this boot. The claim lives in `/run`, so it ends
//! with the boot, as the device does.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The first argument that selects this command.
pub const ARG: &str = "zram-swap";

/// The compression algorithms start tries in order; a kernel without any keeps its own default.
pub const ALGORITHMS: [&str; 4] = ["lz4", "zstd", "lzo-rle", "lzo"];

/// The swap priority of `/dev/zram0`, above any disk swap.
pub const PRIORITY: &str = "100";

/// The bound on one `modprobe`, `mkswap`, `swapon`, `swapoff` or `blkid`.
const COMMAND_LIMIT: Duration = Duration::from_secs(60);

/// The device files and kernel interfaces the command reads and writes.
#[derive(Debug, Clone)]
pub struct Paths {
    /// `/sys/block/zram0`.
    pub block: PathBuf,
    /// `/sys/class/zram-control`.
    pub control: PathBuf,
    /// `/proc/swaps`.
    pub swaps: PathBuf,
    /// `/dev/zram0`.
    pub device: PathBuf,
    /// `/run/zram-swap/zram0`: this boot's claim on the device.
    pub claim: PathBuf,
}

impl Paths {
    fn host() -> Self {
        Self {
            block: "/sys/block/zram0".into(),
            control: "/sys/class/zram-control".into(),
            swaps: "/proc/swaps".into(),
            device: "/dev/zram0".into(),
            claim: "/run/zram-swap/zram0".into(),
        }
    }
}

/// The host utilities start and stop run, each with a fixed argument list.
pub trait Tools {
    /// `modprobe zram`.
    fn load_module(&self) -> Result<(), String>;
    /// `mkswap <device>`.
    fn mkswap(&self, device: &Path) -> Result<(), String>;
    /// `swapon --priority 100 <device>`.
    fn swapon(&self, device: &Path) -> Result<(), String>;
    /// `swapoff <device>`.
    fn swapoff(&self, device: &Path) -> Result<(), String>;
    /// Whether `blkid -p` finds a swap signature on `device`.
    fn holds_swap(&self, device: &Path) -> bool;
}

/// What this boot's claim says the command did to `/dev/zram0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// Start sized the device to these bytes, so stop resets it.
    Sized(u64),
    /// Start turned on swap something else had formatted, so stop only turns it off.
    Adopted,
}

impl Claim {
    fn read(path: &Path) -> Result<Option<Self>, String> {
        let raw = match std::fs::read_to_string(path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        match raw.trim().split_once(' ') {
            Some(("sized", bytes)) => bytes.parse().ok().map(Self::Sized),
            None if raw.trim() == "adopted" => Some(Self::Adopted),
            _ => None,
        }
        .map(Some)
        .ok_or_else(|| format!("{} is not a zram-swap claim", path.display()))
    }

    fn remove(path: &Path) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("remove {}: {e}", path.display()))
            }
            _ => Ok(()),
        }
    }

    fn write(self, path: &Path) -> Result<(), String> {
        use std::os::unix::fs::DirBuilderExt;
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let text = match self {
            Self::Sized(bytes) => format!("sized {bytes}\n"),
            Self::Adopted => "adopted\n".to_owned(),
        };
        std::fs::write(path, text).map_err(|e| format!("write {}: {e}", path.display()))
    }
}

/// What start found and did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Started {
    /// `/dev/zram0` was already an active swap; nothing changed.
    AlreadyActive,
    /// Start sized and formatted the device, or finished its own interrupted setup, and turned it on.
    Formatted,
    /// The device already held swap, and start turned it on.
    Adopted,
}

/// What stop did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    /// No claim from this boot: `/dev/zram0` is not this command's, so it stays as it is.
    NotClaimed,
    /// Turned off swap start had turned on, and reset the device when start had sized it.
    Released,
}

/// Runs `orbit-agent zram-swap start <bytes>` or `orbit-agent zram-swap stop` on this host.
///
/// # Errors
///
/// Bad arguments, or the first failing step of [`start`] or [`stop`].
pub fn main(args: &[OsString]) -> Result<(), String> {
    let args: Vec<&str> = args
        .iter()
        .map(|arg| arg.to_str().ok_or("zram-swap: arguments must be UTF-8"))
        .collect::<Result<_, _>>()?;
    let paths = Paths::host();
    match args.as_slice() {
        ["start", bytes] => {
            let started = start(&paths, &System, parse_size(bytes)?)?;
            tracing::info!(?started, "zram swap started");
        }
        ["stop"] => {
            let stopped = stop(&paths, &System)?;
            tracing::info!(?stopped, "zram swap stopped");
        }
        _ => return Err("usage: orbit-agent zram-swap start <bytes> | stop".to_owned()),
    }
    Ok(())
}

fn parse_size(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|bytes| *bytes >= 4096 && bytes % 4096 == 0)
        .ok_or_else(|| format!("zram-swap: size {raw:?} must be a positive multiple of 4096 bytes"))
}

/// Sets up `/dev/zram0` as swap of `size` bytes at [`PRIORITY`] with the first of [`ALGORITHMS`] the kernel offers.
///
/// # Errors
///
/// The module or device is unavailable, a kernel interface or utility fails, or `/dev/zram0` is sized by something
/// else and holds no swap, which start never formats.
pub fn start(paths: &Paths, tools: &impl Tools, size: u64) -> Result<Started, String> {
    if !paths.control.exists() && !paths.block.exists() {
        tools.load_module()?;
    }
    if !paths.block.exists() {
        add_zram0(paths)?;
    }
    if swap_active(&paths.swaps, &paths.device)? {
        return Ok(Started::AlreadyActive);
    }
    let disksize: u64 = read(&paths.block.join("disksize"))?
        .trim()
        .parse()
        .map_err(|e| format!("parse {}: {e}", paths.block.join("disksize").display()))?;
    let claim = Claim::read(&paths.claim)?;
    let started = if disksize == 0 {
        Claim::Sized(size).write(&paths.claim)?;
        select_algorithm(&paths.block.join("comp_algorithm"))?;
        write(&paths.block.join("disksize"), &size.to_string())?;
        tools.mkswap(&paths.device)?;
        Started::Formatted
    } else if claim == Some(Claim::Sized(disksize)) {
        // This boot's earlier start sized the device and stopped before swap was on.
        if !tools.holds_swap(&paths.device) {
            tools.mkswap(&paths.device)?;
        }
        Started::Formatted
    } else if tools.holds_swap(&paths.device) {
        // Something else sized it, so a stale claim from this boot must not let stop reset it.
        Claim::Adopted.write(&paths.claim)?;
        Started::Adopted
    } else {
        Claim::remove(&paths.claim)?;
        return Err(format!(
            "{} is in use and holds no swap: not formatting it",
            paths.device.display()
        ));
    };
    tools.swapon(&paths.device)?;
    Ok(started)
}

/// Turns off and releases `/dev/zram0` when this boot's [`start`] set it up; otherwise leaves it alone.
///
/// # Errors
///
/// The claim is unreadable, or `swapoff` or the reset fails; the claim then stays for the next stop.
pub fn stop(paths: &Paths, tools: &impl Tools) -> Result<Stopped, String> {
    let Some(claim) = Claim::read(&paths.claim)? else {
        return Ok(Stopped::NotClaimed);
    };
    if swap_active(&paths.swaps, &paths.device)? {
        tools.swapoff(&paths.device)?;
    }
    if let Claim::Sized(_) = claim {
        write(&paths.block.join("reset"), "1")?;
    }
    Claim::remove(&paths.claim)?;
    Ok(Stopped::Released)
}

/// Asks `zram-control` for a device; one that is not `zram0` is handed back, as start manages only `zram0`.
fn add_zram0(paths: &Paths) -> Result<(), String> {
    let id = read(&paths.control.join("hot_add"))?;
    let id = id.trim();
    if id != "0" {
        write(&paths.control.join("hot_remove"), id)?;
        return Err(format!(
            "zram-control added zram{id}, not zram0: {} is missing",
            paths.block.display()
        ));
    }
    if paths.block.exists() {
        Ok(())
    } else {
        Err(format!(
            "{} is missing after hot_add",
            paths.block.display()
        ))
    }
}

/// Writes the first of [`ALGORITHMS`] that `comp_algorithm` lists; keeps the kernel's default when none is listed.
fn select_algorithm(path: &Path) -> Result<(), String> {
    let offered = read(path)?;
    let offered: Vec<&str> = offered
        .split_whitespace()
        .map(|name| name.trim_matches(|c| c == '[' || c == ']'))
        .collect();
    match ALGORITHMS.iter().find(|name| offered.contains(name)) {
        Some(name) => write(path, name),
        None => Ok(()),
    }
}

/// Whether `/proc/swaps` lists `device`.
fn swap_active(swaps: &Path, device: &Path) -> Result<bool, String> {
    let device = device.to_string_lossy();
    Ok(read(swaps)?
        .lines()
        .skip(1)
        .any(|line| line.split_whitespace().next() == Some(&*device)))
}

fn read(path: &Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))
}

/// Writes one value to a kernel attribute in a single `write`.
fn write(path: &Path, value: &str) -> Result<(), String> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .and_then(|mut file| file.write_all(value.as_bytes()))
        .map_err(|e| format!("write {value} to {}: {e}", path.display()))
}

/// The host's own utilities.
struct System;

impl System {
    fn run(program: &str, args: &[&std::ffi::OsStr]) -> Result<orbit_command::Output, String> {
        let mut command = orbit_command::BoundedCommand::new(program, COMMAND_LIMIT);
        command.args(args);
        command.run().map_err(|e| format!("{program}: {e}"))
    }

    fn check(program: &str, args: &[&std::ffi::OsStr]) -> Result<(), String> {
        let out = Self::run(program, args)?;
        if out.success() {
            return Ok(());
        }
        Err(format!(
            "{program} failed: {}",
            orbit_redact::redact_tail(&out.stderr_lossy(), 3)
        ))
    }
}

impl Tools for System {
    fn load_module(&self) -> Result<(), String> {
        Self::check("modprobe", &["zram".as_ref()])
    }

    fn mkswap(&self, device: &Path) -> Result<(), String> {
        Self::check("mkswap", &[device.as_os_str()])
    }

    fn swapon(&self, device: &Path) -> Result<(), String> {
        Self::check(
            "swapon",
            &["--priority".as_ref(), PRIORITY.as_ref(), device.as_os_str()],
        )
    }

    fn swapoff(&self, device: &Path) -> Result<(), String> {
        Self::check("swapoff", &[device.as_os_str()])
    }

    fn holds_swap(&self, device: &Path) -> bool {
        let args: [&std::ffi::OsStr; 6] = [
            "-p".as_ref(),
            "-o".as_ref(),
            "value".as_ref(),
            "-s".as_ref(),
            "TYPE".as_ref(),
            device.as_os_str(),
        ];
        Self::run("blkid", &args)
            .is_ok_and(|out| out.success() && out.stdout_lossy().trim() == "swap")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const HEADER: &str = "Filename\tType\tSize\tUsed\tPriority\n";
    const SIZE: u64 = 1_028_358_144;

    /// A scratch sysfs, `/proc/swaps` and `/run` claim, with fake utilities that act on them as the kernel would.
    struct Fixture {
        _dir: tempfile::TempDir,
        paths: Paths,
        calls: RefCell<Vec<String>>,
        /// The device's signature as `blkid -p` would report it.
        signature: RefCell<Option<&'static str>>,
        /// Utilities that fail, by name.
        failing: RefCell<Vec<&'static str>>,
    }

    impl Fixture {
        fn new(algorithms: &str, disksize: u64) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let paths = Paths {
                block: root.join("sys/block/zram0"),
                control: root.join("sys/class/zram-control"),
                swaps: root.join("proc/swaps"),
                device: "/dev/zram0".into(),
                claim: root.join("run/zram-swap/zram0"),
            };
            std::fs::create_dir_all(&paths.block).unwrap();
            std::fs::create_dir_all(&paths.control).unwrap();
            std::fs::create_dir_all(paths.swaps.parent().unwrap()).unwrap();
            std::fs::write(paths.block.join("comp_algorithm"), algorithms).unwrap();
            std::fs::write(paths.block.join("disksize"), format!("{disksize}\n")).unwrap();
            std::fs::write(&paths.swaps, HEADER).unwrap();
            std::fs::write(paths.block.join("reset"), "").unwrap();
            Self {
                _dir: dir,
                paths,
                calls: RefCell::default(),
                signature: RefCell::new(None),
                failing: RefCell::default(),
            }
        }

        /// The module is loaded but no device exists yet; `hot_add` answers `id`.
        fn without_device(id: &'static str) -> Self {
            let fixture = Self::new("[lz4]\n", 0);
            std::fs::remove_dir_all(&fixture.paths.block).unwrap();
            std::fs::write(fixture.paths.control.join("hot_add"), format!("{id}\n")).unwrap();
            std::fs::write(fixture.paths.control.join("hot_remove"), "").unwrap();
            fixture
        }

        fn active(&self) -> bool {
            swap_active(&self.paths.swaps, &self.paths.device).unwrap()
        }

        fn file(&self, name: &str) -> String {
            std::fs::read_to_string(self.paths.block.join(name)).unwrap()
        }

        fn claim(&self) -> Option<String> {
            std::fs::read_to_string(&self.paths.claim).ok()
        }

        fn calls(&self) -> Vec<String> {
            self.calls.take()
        }

        fn call(&self, name: &'static str, line: String) -> Result<(), String> {
            self.calls.borrow_mut().push(line);
            if self.failing.borrow().contains(&name) {
                Err(format!("{name} failed"))
            } else {
                Ok(())
            }
        }
    }

    impl Tools for Fixture {
        fn load_module(&self) -> Result<(), String> {
            self.call("modprobe", "modprobe zram".into())?;
            std::fs::create_dir_all(&self.paths.block).unwrap();
            std::fs::write(self.paths.block.join("comp_algorithm"), "[lzo-rle] lz4\n").unwrap();
            std::fs::write(self.paths.block.join("disksize"), "0\n").unwrap();
            std::fs::write(self.paths.block.join("reset"), "").unwrap();
            Ok(())
        }

        fn mkswap(&self, device: &Path) -> Result<(), String> {
            self.call("mkswap", format!("mkswap {}", device.display()))?;
            *self.signature.borrow_mut() = Some("swap");
            Ok(())
        }

        fn swapon(&self, device: &Path) -> Result<(), String> {
            self.call(
                "swapon",
                format!("swapon --priority {PRIORITY} {}", device.display()),
            )?;
            let mut swaps = std::fs::read_to_string(&self.paths.swaps).unwrap();
            swaps.push_str(&format!("{}\tpartition\t4\t0\t100\n", device.display()));
            std::fs::write(&self.paths.swaps, swaps).unwrap();
            Ok(())
        }

        fn swapoff(&self, device: &Path) -> Result<(), String> {
            self.call("swapoff", format!("swapoff {}", device.display()))?;
            std::fs::write(&self.paths.swaps, HEADER).unwrap();
            Ok(())
        }

        fn holds_swap(&self, _device: &Path) -> bool {
            *self.signature.borrow() == Some("swap")
        }
    }

    #[test]
    fn fresh_start_selects_algorithm_sizes_formats_and_turns_on_at_priority_100() {
        let f = Fixture::new("lzo [lzo-rle] lz4 zstd\n", 0);
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert_eq!(f.file("comp_algorithm"), "lz4");
        assert_eq!(f.file("disksize"), SIZE.to_string());
        assert_eq!(
            f.calls(),
            ["mkswap /dev/zram0", "swapon --priority 100 /dev/zram0"]
        );
        assert!(f.active());
        assert_eq!(f.claim().as_deref(), Some("sized 1028358144\n"));

        // A kernel without lz4 falls back in order; one without any keeps its default.
        let f = Fixture::new("lzo [lzo-rle] zstd\n", 0);
        start(&f.paths, &f, SIZE).unwrap();
        assert_eq!(f.file("comp_algorithm"), "zstd");
        let f = Fixture::new("[deflate] 842\n", 0);
        start(&f.paths, &f, SIZE).unwrap();
        assert_eq!(f.file("comp_algorithm"), "[deflate] 842\n");
    }

    #[test]
    fn missing_module_is_loaded_and_missing_device_is_added() {
        let f = Fixture::new("[lz4]\n", 0);
        std::fs::remove_dir_all(&f.paths.control).unwrap();
        std::fs::remove_dir_all(&f.paths.block).unwrap();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert_eq!(
            f.calls(),
            [
                "modprobe zram",
                "mkswap /dev/zram0",
                "swapon --priority 100 /dev/zram0"
            ]
        );

        // A failing module load stops start before anything else.
        let f = Fixture::new("[lz4]\n", 0);
        std::fs::remove_dir_all(&f.paths.control).unwrap();
        std::fs::remove_dir_all(&f.paths.block).unwrap();
        f.failing.borrow_mut().push("modprobe");
        assert_eq!(start(&f.paths, &f, SIZE), Err("modprobe failed".into()));
        assert_eq!(f.claim(), None);

        // hot_add answering zram0 without the device appearing is an error.
        let f = Fixture::without_device("0");
        let err = start(&f.paths, &f, SIZE).unwrap_err();
        assert!(err.contains("missing after hot_add"), "{err}");

        // A device other than zram0 is handed back, never set up.
        let f = Fixture::without_device("3");
        let err = start(&f.paths, &f, SIZE).unwrap_err();
        assert!(err.contains("added zram3"), "{err}");
        assert_eq!(
            std::fs::read_to_string(f.paths.control.join("hot_remove")).unwrap(),
            "3"
        );
        assert!(f.calls().is_empty());
    }

    #[test]
    fn repeat_start_and_active_foreign_swap_change_nothing() {
        let f = Fixture::new("[lz4]\n", 0);
        start(&f.paths, &f, SIZE).unwrap();
        f.calls();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::AlreadyActive));
        assert!(f.calls().is_empty());
        assert_eq!(f.claim().as_deref(), Some("sized 1028358144\n"));

        // An active zram0 swap something else set up: no claim, and stop leaves it on.
        let f = Fixture::new("[zstd]\n", 4096);
        f.swapon(&f.paths.device).unwrap();
        f.calls();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::AlreadyActive));
        assert_eq!(f.claim(), None);
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::NotClaimed));
        assert!(f.calls().is_empty());
        assert!(f.active());
        assert_eq!(f.file("disksize"), "4096\n");
    }

    #[test]
    fn foreign_device_is_never_formatted_or_reset() {
        // Sized by something else, holding no swap: refused, untouched.
        let f = Fixture::new("[lz4]\n", 4096);
        let err = start(&f.paths, &f, SIZE).unwrap_err();
        assert!(err.contains("holds no swap: not formatting it"), "{err}");
        assert!(f.calls().is_empty());
        assert_eq!(f.claim(), None);
        assert_eq!(f.file("disksize"), "4096\n");
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::NotClaimed));
        assert_eq!(f.file("reset"), "");

        // Sized by something else as swap: turned on, then only turned off.
        let f = Fixture::new("[lz4]\n", 4096);
        *f.signature.borrow_mut() = Some("swap");
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Adopted));
        assert_eq!(f.calls(), ["swapon --priority 100 /dev/zram0"]);
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::Released));
        assert_eq!(f.calls(), ["swapoff /dev/zram0"]);
        assert_eq!(f.file("reset"), "");
        assert_eq!(f.claim(), None);
    }

    #[test]
    fn stop_releases_own_device_and_start_sets_it_up_again() {
        let f = Fixture::new("[lz4]\n", 0);
        start(&f.paths, &f, SIZE).unwrap();
        f.calls();
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::Released));
        assert_eq!(f.calls(), ["swapoff /dev/zram0"]);
        assert_eq!(f.file("reset"), "1");
        assert!(!f.active());
        assert_eq!(f.claim(), None);
        // The kernel's reset returns disksize to 0.
        std::fs::write(f.paths.block.join("disksize"), "0\n").unwrap();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert!(f.active());
        // A second stop with no claim does nothing.
        stop(&f.paths, &f).unwrap();
        f.calls();
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::NotClaimed));
        assert!(f.calls().is_empty());
    }

    #[test]
    fn interrupted_or_failed_start_is_finished_by_a_retry() {
        // Killed after claiming, before sizing: the device is still unsized, so the retry starts over.
        let f = Fixture::new("[lz4]\n", 0);
        Claim::Sized(SIZE).write(&f.paths.claim).unwrap();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert!(f.active());

        // mkswap fails after sizing: the claim lets the retry format its own device.
        let f = Fixture::new("[lz4]\n", 0);
        f.failing.borrow_mut().push("mkswap");
        assert_eq!(start(&f.paths, &f, SIZE), Err("mkswap failed".into()));
        assert_eq!(f.file("disksize"), SIZE.to_string());
        f.failing.borrow_mut().clear();
        f.calls();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert_eq!(
            f.calls(),
            ["mkswap /dev/zram0", "swapon --priority 100 /dev/zram0"]
        );

        // swapon fails after formatting: the retry only turns it on.
        let f = Fixture::new("[lz4]\n", 0);
        f.failing.borrow_mut().push("swapon");
        assert!(start(&f.paths, &f, SIZE).is_err());
        f.failing.borrow_mut().clear();
        f.calls();
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Formatted));
        assert_eq!(f.calls(), ["swapon --priority 100 /dev/zram0"]);

        // A claim for another size is not this device's setup: refused, and the stale claim no longer lets stop
        // reset the device.
        let f = Fixture::new("[lz4]\n", 8192);
        Claim::Sized(SIZE).write(&f.paths.claim).unwrap();
        assert!(start(&f.paths, &f, SIZE).is_err());
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::NotClaimed));
        assert!(f.calls().is_empty());
        assert_eq!(f.file("reset"), "");

        // The same stale claim on a device something else formatted as swap: adopted, so stop only turns it off.
        let f = Fixture::new("[lz4]\n", 8192);
        Claim::Sized(SIZE).write(&f.paths.claim).unwrap();
        *f.signature.borrow_mut() = Some("swap");
        assert_eq!(start(&f.paths, &f, SIZE), Ok(Started::Adopted));
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::Released));
        assert_eq!(f.file("reset"), "");
    }

    #[test]
    fn failed_stop_keeps_the_claim_for_the_next_stop() {
        let f = Fixture::new("[lz4]\n", 0);
        start(&f.paths, &f, SIZE).unwrap();
        f.failing.borrow_mut().push("swapoff");
        assert_eq!(stop(&f.paths, &f), Err("swapoff failed".into()));
        assert!(f.active());
        assert_eq!(f.file("reset"), "");
        assert!(f.claim().is_some());
        f.failing.borrow_mut().clear();
        assert_eq!(stop(&f.paths, &f), Ok(Stopped::Released));
        assert_eq!(f.file("reset"), "1");
    }

    #[test]
    fn arguments_are_checked() {
        assert_eq!(parse_size("1028358144"), Ok(SIZE));
        for bad in ["0", "4095", "4097", "-4096", "lots"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
        assert!(main(&["status".into()]).is_err());
        assert!(main(&["start".into()]).is_err());
        assert!(main(&["stop".into(), "now".into()]).is_err());
        assert!(
            Claim::read(Path::new("/nonexistent/zram0"))
                .unwrap()
                .is_none()
        );
    }
}
