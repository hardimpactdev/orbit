//! A version folder built under a sibling staging name and published by one rename, so the version folder is never seen
//! half written and an install that already serves it stays usable until the new one is complete.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

use rustix::fs::{CWD, RenameFlags, renameat_with};

/// Whether `name` is one plain, visible folder name: no separator, `.` or `..`, and no leading dot (which would collide
/// with a staging folder).
pub fn plain_name(name: &str) -> bool {
    let parts = Path::new(name).components().collect::<Vec<_>>();
    matches!(parts.as_slice(), [Component::Normal(_)])
        && !name.starts_with('.')
        && !name.contains('/')
}

/// What publishing does when the version folder already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// Refuse: a folder that exists is already complete.
    Keep,
    /// Swap it out in one exchange, then remove it: it holds an incomplete earlier install of the same version.
    Replace,
}

/// The staging folder `<parent>/.<name>.stage` beside a version folder `<parent>/<name>`. It is removed when dropped
/// unless [`Staged::publish`] moved it into place.
#[derive(Debug)]
pub struct Staged {
    path: PathBuf,
    dir: PathBuf,
    /// Whether the staging path no longer exists because it became the version folder.
    published: bool,
}

impl Staged {
    /// A new, empty staging folder (mode 0755) beside `dir`, replacing whatever an interrupted run left there.
    pub fn new(dir: &Path) -> io::Result<Self> {
        let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent folder", dir.display()),
            ));
        };
        let mut stage_name = std::ffi::OsString::from(".");
        stage_name.push(name);
        stage_name.push(".stage");
        let path = parent.join(stage_name);
        fs::create_dir_all(parent)?;
        remove(&path)?;
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(Self {
            path,
            dir: dir.to_path_buf(),
            published: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the staging folder to the version folder in one rename. With [`Existing::Replace`] an existing version
    /// folder is exchanged with the staging folder atomically, so its path always names a whole install, and the old
    /// one is removed afterwards (a process still running from it keeps its open files).
    pub fn publish(mut self, existing: Existing) -> io::Result<()> {
        match renameat_with(CWD, &self.path, CWD, &self.dir, RenameFlags::NOREPLACE) {
            Ok(()) => {
                self.published = true;
                Ok(())
            }
            Err(rustix::io::Errno::EXIST) if existing == Existing::Replace => {
                if !fs::symlink_metadata(&self.dir)?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("{} is not a folder", self.dir.display()),
                    ));
                }
                renameat_with(CWD, &self.path, CWD, &self.dir, RenameFlags::EXCHANGE)?;
                // The staging path now holds the replaced install; dropping `self` removes it.
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        if self.published {
            return;
        }
        if let Err(error) = remove(&self.path) {
            tracing::warn!(path = %self.path.display(), %error, "failed to remove staging folder");
        }
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

/// Makes every entry under `root` readable by all and writable by its owner alone (`chmod -R go-w,a+rX`), owned by
/// root when the agent runs as root. Links are never followed and keep their own mode.
pub fn seal(root: &Path) -> io::Result<()> {
    seal_with(root, 0)
}

/// As [`seal`], and writable by its owner too (`chmod -R u+rwX,go+rX,go-w`), for a tree its owner rewrites, such as
/// the Vite+ home.
pub fn seal_writable(root: &Path) -> io::Result<()> {
    seal_with(root, 0o600)
}

fn seal_with(root: &Path, owner: u32) -> io::Result<()> {
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    let as_root = unsafe { libc::geteuid() } == 0;
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path)?;
        if as_root {
            std::os::unix::fs::lchown(&path, Some(0), Some(0))?;
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode() & 0o7777;
        let search = if meta.is_dir() || mode & 0o111 != 0 {
            0o111
        } else {
            0
        };
        let sealed = (mode & !0o022) | 0o444 | owner | search;
        if sealed != mode {
            fs::set_permissions(&path, fs::Permissions::from_mode(sealed))?;
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        }
    }
    Ok(())
}

use orbit_command::BoundedCommand;
use std::time::Duration;
/// How many more times a just-unpacked executable is started while the kernel refuses it as busy.
const BUSY_RETRIES: u32 = 5;

/// Runs the command `build` makes, again (up to [`BUSY_RETRIES`] more times, 10 ms apart and doubling) while the kernel
/// refuses its just-unpacked program as busy (`ETXTBSY`). A process another thread of the agent forks while the file
/// is still open for writing holds that handle until it runs its own program, so the refusal ends within milliseconds.
pub fn run_unpacked(
    build: impl Fn() -> BoundedCommand,
) -> Result<orbit_command::Output, orbit_command::Error> {
    let mut attempt = 0;
    loop {
        match build().run() {
            Err(orbit_command::Error::Spawn(error))
                if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < BUSY_RETRIES =>
            {
                std::thread::sleep(Duration::from_millis(10 << attempt));
                attempt += 1;
            }
            other => return other,
        }
    }
}
