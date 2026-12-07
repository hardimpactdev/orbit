//! Managed SSH account path checks, preparation, sudoers validation, and `StrictModes` verification.
//!
//! Ported from `apps/agent/src/commands/node_bootstrap.rs` (`feat/gateway-rust-migration`):
//! refuses symlinks and unsafe paths before touching packages or files, preserves existing
//! `.ssh`/`.orbit` directory modes, handles missing trailing newlines in `authorized_keys`,
//! validates the sudoers candidate with `visudo -cf` before writing access files, and verifies
//! sshd `StrictModes` before root SSH login closes.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use super::{Files, Host, RequireSuccess, SetupError, run};

/// Private 0700 temporary folder removed on drop, for staging `visudo -cf` candidates.
struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> io::Result<Self> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("orbit-setup-{pid}-{n}"));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate temporary staging directory",
        ))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Whether a checked path must be a real directory or a real regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Directory,
    File,
}

/// Whether a checked path must already exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    Required,
    Optional,
}

/// A local login account as `getent passwd` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
    pub shell: String,
}

impl Account {
    /// Looks up `name` via `getent passwd`. Returns `Ok(None)` when the account does not exist.
    pub fn lookup(host: &mut impl Host, name: &str) -> Result<Option<Self>, SetupError> {
        let output = run(
            host,
            &["/usr/bin/getent", "passwd", name],
            10,
            "account",
            RequireSuccess::No,
        )?;
        if output.code == 2 {
            return Ok(None);
        }
        if output.code != 0 {
            return Err(SetupError::failed("account", "getent passwd failed"));
        }
        let account = Self::parse(&output.stdout)
            .filter(|a| a.name == name)
            .ok_or_else(|| SetupError::failed("account", "unreadable passwd entry"))?;
        if account.uid == 0 || !account.home.is_absolute() || account.home == Path::new("/") {
            return Err(SetupError::failed(
                "account",
                "login user has uid 0 or an unsafe home path",
            ));
        }
        Ok(Some(account))
    }

    pub fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.trim_end_matches(['\r', '\n']).split(':').collect();
        if fields.len() != 7 {
            return None;
        }
        Some(Self {
            name: fields[0].into(),
            uid: fields[2].parse().ok()?,
            gid: fields[3].parse().ok()?,
            home: fields[5].into(),
            shell: fields[6].into(),
        })
    }
}

/// Refuses symlinks and wrong file types at `path`.
pub fn real_path(path: &Path, kind: PathKind, presence: Presence) -> Result<(), SetupError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            let matches = match kind {
                PathKind::Directory => meta.is_dir(),
                PathKind::File => meta.is_file(),
            };
            if matches {
                Ok(())
            } else {
                Err(SetupError::unsafe_path(path))
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound && presence == Presence::Optional => {
            Ok(())
        }
        Err(_) => Err(SetupError::unsafe_path(path)),
    }
}

/// Verifies `home`, `.ssh`, `.orbit`, and `.ssh/authorized_keys` are real paths (never symlinks).
pub fn check_account(account: &Account) -> Result<(), SetupError> {
    real_path(&account.home, PathKind::Directory, Presence::Required)?;
    for child in [".ssh", ".orbit"] {
        real_path(
            &account.home.join(child),
            PathKind::Directory,
            Presence::Optional,
        )?;
    }
    real_path(
        &account.home.join(".ssh/authorized_keys"),
        PathKind::File,
        Presence::Optional,
    )
}

/// Verifies `/etc/sudoers.d` and the prefixed sudoers rule file are real paths (never symlinks).
pub fn check_sudo_paths(
    files: &Files,
    prefix: &str,
    user: &str,
    dir_presence: Presence,
) -> Result<PathBuf, SetupError> {
    let sudoers = files.path("/etc/sudoers.d");
    real_path(&sudoers, PathKind::Directory, dir_presence)?;
    let rule = sudoers.join(format!("{prefix}-{user}"));
    real_path(&rule, PathKind::File, Presence::Optional)?;
    Ok(rule)
}

/// The algorithm and base64 fields of one SSH public key line.
pub fn key_fields(line: &str) -> Option<(String, String)> {
    let mut fields = line.split_ascii_whitespace();
    let algorithm = fields.next()?;
    let data = fields.next()?;
    (algorithm.starts_with("ssh-")
        || algorithm.starts_with("ecdsa-")
        || algorithm.starts_with("sk-"))
    .then(|| (algorithm.to_string(), data.to_string()))
}

/// Whether one `authorized_keys` line, options and all, holds `key`.
pub fn holds_key(line: &str, key: &(String, String)) -> bool {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    fields
        .windows(2)
        .any(|pair| pair[0] == key.0 && pair[1] == key.1)
}

/// Ensures the account, `.ssh`, `.orbit`, `authorized_keys`, and sudoers rule are safely in place,
/// then verifies `StrictModes` ownership/permissions and login shell.
pub fn prepare_and_verify(
    files: &Files,
    host: &mut impl Host,
    prefix: &str,
    user: &str,
    public_key: &str,
    key: &(String, String),
    prior: Option<Account>,
) -> Result<Account, SetupError> {
    let account = match prior {
        Some(existing) => existing,
        None => {
            run(
                host,
                &[
                    "/usr/sbin/useradd",
                    "--create-home",
                    "--shell",
                    "/bin/bash",
                    "--",
                    user,
                ],
                30,
                "account-create",
                RequireSuccess::Yes,
            )?;
            Account::lookup(host, user)?
                .ok_or_else(|| SetupError::failed("account-create", "created account not found"))?
        }
    };
    check_account(&account)?;
    let rule = check_sudo_paths(files, prefix, user, Presence::Required)?;

    let has_sudo = run(
        host,
        &[
            "/usr/bin/sudo",
            "-n",
            "-u",
            user,
            "--",
            "/usr/bin/sudo",
            "-n",
            "true",
        ],
        10,
        "sudo-check",
        RequireSuccess::No,
    )?
    .code
        == 0;

    let content = format!("{user} ALL=(ALL) NOPASSWD: ALL\n");
    if !has_sudo {
        let work = WorkDir::new()
            .map_err(|e| SetupError::failed("sudo-stage", format!("tempdir: {e}")))?;
        let candidate = work.path().join("sudoers");
        fs::write(&candidate, &content)
            .map_err(|e| SetupError::failed("sudo-stage", format!("write candidate: {e}")))?;
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o440))
            .map_err(|e| SetupError::failed("sudo-stage", format!("chmod candidate: {e}")))?;
        let candidate_str = candidate.to_string_lossy();
        run(
            host,
            &["/usr/sbin/visudo", "-cf", &candidate_str],
            10,
            "sudo-validate",
            RequireSuccess::Yes,
        )?;
    }

    // Create missing `.ssh` and `.orbit` as 0700 owned by the account; preserve existing modes.
    for child in [".ssh", ".orbit"] {
        let path = account.home.join(child);
        if !path.exists() {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(|e| {
                    SetupError::failed("account-directory", format!("{}: {e}", path.display()))
                })?;
            let dir = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&path)
                .map_err(|e| {
                    SetupError::failed("account-directory", format!("{}: {e}", path.display()))
                })?;
            rustix::fs::fchown(
                &dir,
                Some(rustix::fs::Uid::from_raw(account.uid)),
                Some(rustix::fs::Gid::from_raw(account.gid)),
            )
            .map_err(|e| {
                SetupError::failed("account-directory", format!("{}: {e}", path.display()))
            })?;
        }
    }

    let keys_path = account.home.join(".ssh/authorized_keys");
    let mut keys = fs::OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&keys_path)
        .map_err(|e| {
            SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display()))
        })?;
    rustix::fs::fchown(
        &keys,
        Some(rustix::fs::Uid::from_raw(account.uid)),
        Some(rustix::fs::Gid::from_raw(account.gid)),
    )
    .map_err(|e| SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display())))?;
    keys.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|e| {
            SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display()))
        })?;

    let mut bytes = Vec::new();
    keys.seek(SeekFrom::Start(0))
        .and_then(|_| keys.read_to_end(&mut bytes))
        .map_err(|e| {
            SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display()))
        })?;
    let text = String::from_utf8_lossy(&bytes);
    if !text
        .lines()
        .any(|line| line == public_key || holds_key(line, key))
    {
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            keys.write_all(b"\n").map_err(|e| {
                SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display()))
            })?;
        }
        writeln!(keys, "{public_key}").map_err(|e| {
            SetupError::failed("authorized-keys", format!("{}: {e}", keys_path.display()))
        })?;
    }

    if !has_sudo {
        files
            .publish(&rule, content.as_bytes(), 0o440, files.uid, files.gid)
            .map_err(|e| SetupError::failed("sudo-publish", format!("{}: {e}", rule.display())))?;
    }

    check_key_login(&account, key)?;
    Ok(account)
}

/// Verifies the account has a login shell and `authorized_keys` holds `key` in real files and
/// folders that sshd's `StrictModes` accepts (owned by the user or root, not group/other writable).
pub fn check_key_login(account: &Account, key: &(String, String)) -> Result<(), SetupError> {
    if account.shell.ends_with("/nologin")
        || account.shell.ends_with("/false")
        || account.shell.is_empty()
    {
        return Err(SetupError::failed(
            "account",
            format!("login user {} has no login shell", account.name),
        ));
    }
    let ssh = account.home.join(".ssh");
    let keys = ssh.join("authorized_keys");
    for (path, kind) in [
        (&account.home, PathKind::Directory),
        (&ssh, PathKind::Directory),
        (&keys, PathKind::File),
    ] {
        real_path(path, kind, Presence::Required)?;
        let meta = fs::symlink_metadata(path)
            .map_err(|e| SetupError::failed("account", format!("{}: {e}", path.display())))?;
        if (meta.uid() != account.uid && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
            return Err(SetupError::failed(
                "account",
                format!(
                    "{} must belong to {} and not be writable by group or others",
                    path.display(),
                    account.name
                ),
            ));
        }
    }
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&keys)
        .map_err(|e| SetupError::failed("authorized-keys", format!("{}: {e}", keys.display())))?;
    let mut content = String::new();
    file.read_to_string(&mut content)
        .map_err(|e| SetupError::failed("authorized-keys", format!("{}: {e}", keys.display())))?;
    if !content.lines().any(|line| holds_key(line, key)) {
        return Err(SetupError::failed(
            "authorized-keys",
            format!("{} does not hold the Gateway's key", keys.display()),
        ));
    }
    Ok(())
}
