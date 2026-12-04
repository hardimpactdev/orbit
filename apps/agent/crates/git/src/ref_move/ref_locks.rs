//! Native files-backend lock ownership for one typed Git mutation.
//! Run as the workspace account. The caller verifies the repository and
//! supplies the exact lock paths its publication will need.
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::io::AsRawFd as _;
use std::path::{Component, Path, PathBuf};

use libc::{O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK};

#[derive(Clone, Copy)]
pub(super) enum PublishMode {
    Inherit,
    Preserve(u32),
    Shared(u32),
    Explicit(u32),
}

impl PublishMode {
    fn apply(self, file: &File) -> io::Result<()> {
        let mode = file.metadata()?.permissions().mode();
        let wanted = match self {
            Self::Inherit => mode,
            Self::Preserve(wanted) => wanted,
            Self::Shared(bits) => mode | bits,
            Self::Explicit(bits) => (mode & !0o777) | bits,
        };
        file.set_permissions(fs::Permissions::from_mode(wanted))
    }
}

pub(super) struct NativeLocks {
    gitdir: File,
    records_dir: File,
    records: PathBuf,
    /// Keeps retries of one exact operation from running concurrently.
    owner: File,
}

impl Drop for NativeLocks {
    fn drop(&mut self) {
        // A fork can keep the open file description alive after we close our descriptor.
        let _ = self.owner.unlock();
    }
}

impl NativeLocks {
    /// The plan binds the stable operation identity and request parameters to this
    /// lock set. Reopening with changed bytes refuses even if a lock is absent.
    #[cfg(test)]
    pub(super) fn open(gitdir: &Path, sequence: &str, plan: &[u8]) -> io::Result<Self> {
        Self::for_directory(pin_directory(gitdir)?, sequence, plan)
    }

    pub(super) fn for_directory(gitdir: File, sequence: &str, plan: &[u8]) -> io::Result<Self> {
        if sequence.is_empty()
            || sequence.len() > 120
            || !sequence
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(invalid("invalid native ref transaction identity"));
        }
        let records_dir = folders(
            &gitdir,
            Path::new(&format!("ref-transaction-{sequence}")),
            true,
        )?;
        let records = fd_path(&records_dir);
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(records.join("owner"))?;
        if !owner.metadata()?.is_file() {
            return Err(invalid("transaction owner is not a regular file"));
        }
        owner.try_lock()?;
        let locks = Self {
            gitdir,
            records_dir,
            records,
            owner,
        };
        locks.confirm_plan(plan)?;
        Ok(locks)
    }

    fn confirm_plan(&self, plan: &[u8]) -> io::Result<()> {
        let identity = self.gitdir.metadata()?;
        let mut durable_plan = format!("{}:{}\n", identity.dev(), identity.ino()).into_bytes();
        durable_plan.extend_from_slice(plan);
        let confirmed = self.records.join("plan");
        match bounded_file(&confirmed, 64 * 1024)? {
            Some(held) if held == durable_plan => {}
            Some(_) => {
                return Err(invalid(
                    "another request or Git directory owns this native ref transaction",
                ));
            }
            None => {
                let staging = self.records.join("plan-next");
                remove_regular(&staging)?;
                let mut file = new_file(&staging)?;
                file.write_all(&durable_plan)?;
                file.sync_all()?;
                fs::rename(staging, confirmed)?;
                self.records_dir.sync_all()?;
            }
        }
        Ok(())
    }

    /// The staged inode is durable before Git sees its lock name. A retry can
    /// distinguish its own lock from a foreign lock regardless of when it died.
    pub(super) fn claim(&self, native: &Path) -> io::Result<()> {
        let (record, lock, _held_parent) = self.identities(native)?;
        match new_file(&record) {
            Ok(file) => {
                file.sync_all()?;
                File::open(&self.records)?.sync_all()?;
            }
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists
                    && fs::symlink_metadata(&record)?.is_file() => {}
            Err(err) => return Err(err),
        }
        match fs::hard_link(&record, &lock) {
            Ok(()) => File::open(parent(&lock)?)?.sync_all(),
            Err(err)
                if err.kind() == io::ErrorKind::AlreadyExists && same_inode(&record, &lock)? =>
            {
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    /// Publish under a still-held native Git lock. A distinct private staged file
    /// leaves the native lock in place until the caller verifies the complete rename.
    ///
    /// The caller persists the per-resource before and after values before the
    /// first publication. A replay accepts only exactly one of those values.
    pub(super) fn publish(
        &self,
        destination: &Path,
        before: Option<&[u8]>,
        desired: Option<&[u8]>,
        mode: PublishMode,
    ) -> io::Result<bool> {
        let path = destination
            .to_str()
            .ok_or_else(|| invalid("invalid native ref resource"))?;
        let native = PathBuf::from(format!("{path}.lock"));
        let (record, lock, parent) = self.identities(&native)?;
        if !same_inode(&record, &lock)? {
            return Err(invalid("native resource lock is no longer owned"));
        }
        let destination = fd_path(&parent).join(
            destination
                .file_name()
                .ok_or_else(|| invalid("native ref resource has no name"))?,
        );
        let held = bounded_file(&destination, 16 * 1024 * 1024)?;
        if held.as_deref() == desired {
            return Ok(false);
        }
        if held.as_deref() != before {
            return Err(invalid(
                "native ref resource changed outside the admitted transaction",
            ));
        }
        if let Some(desired) = desired {
            let staged = record.with_extension("publish");
            remove_regular(&staged)?;
            let mut file = open_new(&staged, 0o666)?;
            mode.apply(&file)?;
            file.write_all(desired)?;
            file.sync_all()?;
            if !same_inode(&record, &lock)? {
                return Err(invalid(
                    "native resource lock was replaced before publication",
                ));
            }
            fs::rename(staged, &destination)?;
        } else {
            if !same_inode(&record, &lock)? {
                return Err(invalid("native resource lock was replaced before deletion"));
            }
            fs::remove_file(&destination)?;
        }
        parent.sync_all()?;
        Ok(true)
    }

    pub(super) fn resource_mode(&self, path: &Path) -> io::Result<Option<u32>> {
        let leaf = path
            .file_name()
            .ok_or_else(|| invalid("missing Git file name"))?;
        let directory = folders(&self.gitdir, parent(path)?, false)?;
        match fs::symlink_metadata(fd_path(&directory).join(leaf)) {
            Ok(metadata) if metadata.is_file() => Ok(Some(metadata.mode() & 0o777)),
            Ok(_) => Err(invalid("expected an ordinary Git file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn ensure_dirs(&self, path: &Path) -> io::Result<()> {
        folders(&self.gitdir, path, true)?;
        Ok(())
    }

    pub(super) fn resource(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
        let leaf = path
            .file_name()
            .ok_or_else(|| invalid("missing Git file name"))?;
        let parent = folders(
            &self.gitdir,
            path.parent()
                .ok_or_else(|| invalid("missing Git file parent"))?,
            false,
        )?;
        bounded_file(&fd_path(&parent).join(leaf), 16 * 1024 * 1024)
    }

    pub(super) fn read_record(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        bounded_file(&self.record_path(name)?, 64 * 1024 * 1024)
    }

    pub(super) fn remove_record(&self, name: &str) -> io::Result<()> {
        remove_regular(&self.record_path(name)?)?;
        self.records_dir.sync_all()
    }

    pub(super) fn write_record(&self, name: &str, data: &[u8]) -> io::Result<()> {
        if data.len() > 64 * 1024 * 1024 {
            return Err(invalid("native ref transaction record exceeds its bound"));
        }
        let record = self.record_path(name)?;
        if let Some(held) = self.read_record(name)? {
            return if held == data {
                Ok(())
            } else {
                Err(invalid("native ref transaction record changed"))
            };
        }
        let staged = record.with_extension("next");
        remove_regular(&staged)?;
        let mut file = new_file(&staged)?;
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(staged, record)?;
        File::open(&self.records)?.sync_all()
    }

    fn record_path(&self, name: &str) -> io::Result<PathBuf> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(invalid("invalid native ref transaction record name"));
        }
        Ok(self.records.join(format!("record-{name}")))
    }

    pub(super) fn release(&self, native: &Path) -> io::Result<bool> {
        let (record, lock, _held_parent) = self.identities(native)?;
        if !same_inode(&record, &lock)? {
            return Ok(false);
        }
        fs::remove_file(&lock)?;
        File::open(parent(&lock)?)?.sync_all()?;
        Ok(true)
    }

    fn identities(&self, native: &Path) -> io::Result<(PathBuf, PathBuf, File)> {
        let text = native
            .to_str()
            .filter(|name| name.as_bytes().ends_with(b".lock") && name.len() <= 100)
            .ok_or_else(|| invalid("invalid native lock path"))?;
        let name = native
            .file_name()
            .ok_or_else(|| invalid("missing lock file name"))?;
        let parent = folders(
            &self.gitdir,
            native.parent().ok_or_else(|| invalid("missing parent"))?,
            false,
        )?;
        let lock = fd_path(&parent).join(name);
        let native_text = text;
        // Hex is injective and keeps slashes out of the flat record filenames.
        let mut token = String::with_capacity(native_text.len() * 2);
        for byte in native_text.bytes() {
            write!(token, "{byte:02x}").expect("writing to a String cannot fail");
        }
        Ok((self.records.join(token), lock, parent))
    }
}

fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| invalid("missing native lock parent"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub(super) fn fd_path(file: &File) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(O_DIRECTORY | O_NOFOLLOW)
        .open(path)
}

pub(super) fn pin_directory(path: &Path) -> io::Result<File> {
    let relative = path
        .strip_prefix("/")
        .map_err(|_| invalid("directory must be absolute"))?;
    folders(&open_directory(Path::new("/"))?, relative, false)
}

#[expect(
    clippy::fn_params_excessive_bools,
    reason = "The flags represent independent properties of the request"
)]
pub(super) fn folders(root: &File, relative: &Path, create: bool) -> io::Result<File> {
    let mut held = root.try_clone()?;
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(invalid("unsafe native directory"));
        };
        let path = fd_path(&held).join(name);
        held = match open_directory(&path) {
            Ok(folder) => folder,
            Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&path) {
                    Ok(()) => held.sync_all()?,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
                open_directory(&path)?
            }
            Err(error) => return Err(error),
        };
    }
    Ok(held)
}

fn bounded_file(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > limit {
        return Err(invalid("expected a bounded ordinary Git file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > limit) {
        return Err(invalid("the Git file exceeded its read bound"));
    }
    Ok(Some(bytes))
}

fn new_file(path: &Path) -> io::Result<File> {
    open_new(path, 0o600)
}

fn open_new(path: &Path, mode: u32) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

fn remove_regular(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::remove_file(path),
        Ok(_) => Err(invalid("staging path is not a regular file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn same_inode(left: &Path, right: &Path) -> io::Result<bool> {
    let identity = |path| -> io::Result<Option<(u64, u64)>> {
        match fs::symlink_metadata(path) {
            Ok(entry) if entry.is_file() => Ok(Some((entry.dev(), entry.ino()))),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    };
    let a = identity(left)?;
    let b = identity(right)?;
    Ok(a.is_some() && a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::time::{SystemTime, UNIX_EPOCH};

    const SOURCE: &str = "refs/heads/draft.lock";
    const DESTINATION: &str = "refs/heads/final.lock";
    const HEAD: &str = "HEAD.lock";
    const PLAN: &[u8] = b"draft -> final at admitted revision";

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path =
                std::env::temp_dir().join(format!("git-native-{}-{now}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn git(tree: &Path, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .arg("-C")
            .arg(tree)
            .args([
                "-c",
                "user.name=Proof",
                "-c",
                "user.email=proof@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap()
    }

    #[test]
    fn replay_can_reacquire_while_a_duplicate_owner_descriptor_is_open() {
        let tree = Temp::new();
        let held = NativeLocks::open(&tree.0, "proof", PLAN).unwrap();
        let duplicate = held.owner.try_clone().unwrap();
        assert!(matches!(
            NativeLocks::open(&tree.0, "proof", PLAN),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock
        ));

        drop(held);
        let _replay = NativeLocks::open(&tree.0, "proof", PLAN).unwrap();
        drop(duplicate);
    }

    #[test]
    fn child_exits_with_native_locks_for_replay() {
        let Ok(path) = std::env::var("NATIVE_REF_CHILD") else {
            return;
        };
        let held = NativeLocks::open(Path::new(&path), "proof", PLAN).unwrap();
        held.claim(Path::new(HEAD)).unwrap();
        held.claim(Path::new(SOURCE)).unwrap();
        std::process::exit(0);
    }

    #[test]
    fn replay_recovers_its_native_locks_and_leaves_a_foreign_one_alone() {
        let tree = Temp::new();
        assert!(git(&tree.0, &["init", "--ref-format=files", "-b", "draft"])
            .status
            .success());
        assert!(git(&tree.0, &["commit", "--allow-empty", "-m", "seed"])
            .status
            .success());
        let dotgit = tree.0.join(".git");
        fs::write(dotgit.join(DESTINATION), b"foreign writer").unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{}::child_exits_with_native_locks_for_replay",
                    module_path!().split_once("::").unwrap().1
                ),
            ])
            .env("NATIVE_REF_CHILD", &dotgit)
            .output()
            .unwrap();
        assert!(child.status.success());
        let initial = git(&tree.0, &["rev-parse", "HEAD"]).stdout;
        let blocked = git(&tree.0, &["commit", "--allow-empty", "-m", "blocked"]);
        assert!(!blocked.status.success());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains(".lock"));
        assert_eq!(git(&tree.0, &["rev-parse", "HEAD"]).stdout, initial);

        assert!(matches!(
            NativeLocks::open(&dotgit, "proof", b"changed plan"),
            Err(error) if error.kind() == io::ErrorKind::InvalidInput
        ));
        let replay = NativeLocks::open(&dotgit, "proof", PLAN).unwrap();
        assert!(NativeLocks::open(&dotgit, "proof", PLAN).is_err());
        replay.claim(Path::new(HEAD)).unwrap();
        replay.claim(Path::new(SOURCE)).unwrap();
        assert!(replay.claim(Path::new(DESTINATION)).is_err());
        assert!(!replay.release(Path::new(DESTINATION)).unwrap());
        assert_eq!(
            fs::read(dotgit.join(DESTINATION)).unwrap(),
            b"foreign writer"
        );
        assert!(replay.release(Path::new(SOURCE)).unwrap());
        assert!(replay.release(Path::new(HEAD)).unwrap());
        assert!(
            git(&tree.0, &["commit", "--allow-empty", "-m", "after replay"])
                .status
                .success()
        );
    }

    #[test]
    fn child_exits_after_publishing_destination() {
        let Ok(path) = std::env::var("NATIVE_REF_PUBLISH_CHILD") else {
            return;
        };
        let tree = Path::new(&path);
        let commit = git(tree, &["rev-parse", "HEAD"]).stdout;
        let held = NativeLocks::open(&tree.join(".git"), "proof", PLAN).unwrap();
        for path in [HEAD, SOURCE, DESTINATION, "packed-refs.lock", "config.lock"] {
            held.claim(Path::new(path)).unwrap();
        }
        held.publish(
            Path::new("refs/heads/final"),
            None,
            Some(&commit),
            PublishMode::Inherit,
        )
        .unwrap();
        std::process::exit(0);
    }

    #[test]
    fn replay_keeps_git_writers_fenced_across_destination_publication() {
        let tree = Temp::new();
        assert!(git(&tree.0, &["init", "--ref-format=files", "-b", "draft"])
            .status
            .success());
        assert!(git(&tree.0, &["commit", "--allow-empty", "-m", "first"])
            .status
            .success());
        let initial = String::from_utf8(git(&tree.0, &["rev-parse", "HEAD"]).stdout).unwrap();
        assert!(git(&tree.0, &["commit", "--allow-empty", "-m", "admitted"])
            .status
            .success());
        let commit = git(&tree.0, &["rev-parse", "HEAD"]).stdout;
        let expected = std::str::from_utf8(&commit).unwrap().trim();
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!(
                    "{}::child_exits_after_publishing_destination",
                    module_path!().split_once("::").unwrap().1
                ),
            ])
            .env("NATIVE_REF_PUBLISH_CHILD", &tree.0)
            .output()
            .unwrap();
        assert!(child.status.success());
        let blocked = git(
            &tree.0,
            &["update-ref", "refs/heads/final", initial.trim(), expected],
        );
        assert!(!blocked.status.success());
        assert!(String::from_utf8_lossy(&blocked.stderr).contains("final.lock"));
        assert_eq!(
            git(&tree.0, &["symbolic-ref", "HEAD"]).stdout,
            b"refs/heads/draft\n"
        );

        let held = NativeLocks::open(&tree.0.join(".git"), "proof", PLAN).unwrap();
        assert!(!held
            .publish(
                Path::new("refs/heads/final"),
                None,
                Some(&commit),
                PublishMode::Inherit
            )
            .unwrap());
        assert!(held
            .publish(
                Path::new("HEAD"),
                Some(b"ref: refs/heads/draft\n"),
                Some(b"ref: refs/heads/final\n"),
                PublishMode::Inherit,
            )
            .unwrap());
        assert!(held
            .publish(
                Path::new("refs/heads/draft"),
                Some(&commit),
                None,
                PublishMode::Inherit
            )
            .unwrap());
        assert_eq!(git(&tree.0, &["rev-parse", "HEAD"]).stdout, commit);
        assert_eq!(
            git(&tree.0, &["symbolic-ref", "HEAD"]).stdout,
            b"refs/heads/final\n"
        );
        assert!(!git(&tree.0, &["show-ref", "--verify", "refs/heads/draft"])
            .status
            .success());
        for path in ["config.lock", "packed-refs.lock", DESTINATION, SOURCE, HEAD] {
            assert!(held.release(Path::new(path)).unwrap());
        }
        assert!(
            git(&tree.0, &["commit", "--allow-empty", "-m", "after replay"])
                .status
                .success()
        );
    }
}
