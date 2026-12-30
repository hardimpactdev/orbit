//! Shared host Conn Server installation under `<runtime_root>/conn-server/<id>`.
//!
//! Layout:
//! - `<runtime_root>/conn-server/<id>/conn-server` (0755 static musl binary)
//! - `<runtime_root>/conn-server/<id>/chrome.json`
//! - `<runtime_root>/conn-server/<id>/sdk-host/index.mjs`
//! - `<runtime_root>/conn-server/<id>/sdk-host/drivers/claude.mjs`
//! - `<runtime_root>/conn-server/<id>/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json`
//! - `<runtime_root>/conn-server/current -> <id>` (atomic relative symlink)
//!
//! `<id>` is the 64-character lowercase hex SHA-256 of the verified Conn Server archive when pinned via
//! `Settings.conn_server` (so two builds of one version never share a folder). A semver release ID
//! (e.g. `0.7.7`) or a 40-character lowercase hex Git commit SHA is a folder an earlier agent left;
//! an existing Instance keeps running it while it is the active install, but nothing installs one now.
//! Without a verified pinned release nothing falls back: a new Instance requires it
//! ([`require_verified_conn_server`]), and a node with no active install fails closed.
//!
//! Unpacking stages under a sibling hidden directory, validates the single top-level directory and
//! rejects symlinks/path traversal, checks all required files, runs smoke tests (`conn-server
//! --version` and, when host Node is available, `node --check sdk-host/index.mjs`), seals
//! ownership/permissions (`root:root`, `go-w,a+rX`), and publishes atomically via `Staged::publish`.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Compression, Symlinks};
use orbit_command::BoundedCommand;

use super::stage::{self, Existing, Staged};
use crate::executor::roles::Settings;

/// Subdirectory under `<runtime_root>` holding versioned Conn Server releases.
pub const DIR_NAME: &str = "conn-server";
/// Executable filename inside `<runtime_root>/conn-server/<id>/`.
pub const BINARY_NAME: &str = "conn-server";

/// Timeout for Conn Server binary and SDK host smoke checks.
const SMOKE_CHECK_LIMIT: Duration = Duration::from_secs(30);
/// System-only `PATH` used during smoke checks.
const CHECK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Maximum entries inspected while detecting the single top-level folder.
const MAX_INSPECT_ENTRIES: usize = 100_000;
/// Maximum ELF program header table bytes read during static binary verification.
const MAX_ELF_PHDR_BYTES: u64 = 1024 * 1024;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_TYPE_EXEC: u16 = 2;
const ELF_TYPE_DYN: u16 = 3;
#[cfg(any(test, target_arch = "x86_64"))]
const ELF_MACHINE_X86_64: u16 = 62;
#[cfg(any(test, target_arch = "aarch64"))]
const ELF_MACHINE_AARCH64: u16 = 183;
const ELF_PT_INTERP: u32 = 3;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const HOST_ELF_TARGET: Option<(u16, &str)> = Some((ELF_MACHINE_X86_64, "x86_64"));
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const HOST_ELF_TARGET: Option<(u16, &str)> = Some((ELF_MACHINE_AARCH64, "aarch64"));
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "x86_64", target_arch = "aarch64"))
))]
compile_error!("unsupported Linux architecture for Conn Server ELF verification");
#[cfg(not(target_os = "linux"))]
const HOST_ELF_TARGET: Option<(u16, &str)> = None;

/// Files required in every unpacked Conn Server release: `(relative_path, must_be_executable)`.
const REQUIRED_FILES: &[(&str, bool)] = &[
    ("conn-server", true),
    ("chrome.json", false),
    ("sdk-host/index.mjs", false),
    ("sdk-host/drivers/claude.mjs", false),
    (
        "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
        false,
    ),
];

/// Whether `name` is a semver release folder name (`0.7.3`, `1.0.0-rc.1`).
pub(crate) fn is_semver_release(name: &str) -> bool {
    let (core, pre) = match name.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (name, None),
    };
    let run = |part: &str, pred: fn(&u8) -> bool| {
        !part.is_empty() && part.len() <= 32 && part.bytes().all(|b| pred(&b))
    };
    let mut parts = core.split('.');
    let three = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| run(part, u8::is_ascii_digit))
    }) && parts.next().is_none();
    three
        && pre.is_none_or(|pre| {
            pre.split('.')
                .all(|part| run(part, u8::is_ascii_alphanumeric))
        })
}

/// Whether `name` is a valid Conn Server release ID: a 64-char lowercase hex archive SHA-256 digest,
/// a 40-char lowercase hex commit SHA (earlier layout) or a semver release ID.
pub(crate) fn is_conn_server_id(name: &str) -> bool {
    orbit_proto::conn_server::is_valid_sha256(name)
        || orbit_proto::conn_server::is_valid_commit(name)
        || is_semver_release(name)
}

/// Whether `dir` (`<runtime_root>/conn-server/<id>`) holds a complete unpacked Conn Server release.
/// Never follows symlinks for any required entry.
pub(crate) fn is_installed(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    REQUIRED_FILES.iter().all(|&(rel, executable)| {
        fs::symlink_metadata(dir.join(rel)).is_ok_and(|meta| {
            meta.is_file() && (!executable || meta.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Whether `<root>/conn-server/<id>` is installed and complete.
pub(crate) fn conn_server_installed(root: &Path, id: &str) -> bool {
    stage::plain_name(id) && is_conn_server_id(id) && is_installed(&root.join(DIR_NAME).join(id))
}

/// What `<root>/conn-server/current` holds, read without installing or repairing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ActiveConnServer {
    /// `current` does not exist: no Conn Server is installed.
    Missing,
    /// `current` exists but is not a relative link to a complete sibling release folder.
    Corrupt,
    /// `current` could not be read (a permission or other I/O error).
    Unavailable,
    /// `current` names the complete release `id`, whose binary resolves to `binary`.
    Active { id: String, binary: PathBuf },
}

/// Reads `<root>/conn-server/current` and tells a missing install apart from a corrupt or unreadable one.
pub(crate) fn inspect_active_conn_server(root: &Path) -> ActiveConnServer {
    let conn_server_root = root.join(DIR_NAME);
    let current = conn_server_root.join("current");
    let target = match fs::read_link(&current) {
        Ok(target) => target,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return ActiveConnServer::Missing,
        // `EINVAL`: `current` exists but is not a symlink.
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => return ActiveConnServer::Corrupt,
        Err(_) => return ActiveConnServer::Unavailable,
    };
    let mut components = target.components();
    let id = match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => match name.to_str() {
            Some(id) => id.to_owned(),
            None => return ActiveConnServer::Corrupt,
        },
        _ => return ActiveConnServer::Corrupt,
    };
    if !stage::plain_name(&id) || !is_conn_server_id(&id) {
        return ActiveConnServer::Corrupt;
    }
    let dir = conn_server_root.join(&id);
    if !is_installed(&dir) {
        return ActiveConnServer::Corrupt;
    }
    match fs::canonicalize(dir.join(BINARY_NAME)) {
        Ok(binary) => ActiveConnServer::Active { id, binary },
        Err(_) => ActiveConnServer::Corrupt,
    }
}

/// Resolves the currently active Conn Server under `root`: reads `<root>/conn-server/current`,
/// verifies it points to a sibling release ID whose directory is complete, and returns
/// `(active_id, canonical_binary_path)`.
pub(crate) fn active_conn_server(root: &Path) -> Option<(String, PathBuf)> {
    match inspect_active_conn_server(root) {
        ActiveConnServer::Active { id, binary } => Some((id, binary)),
        ActiveConnServer::Missing | ActiveConnServer::Corrupt | ActiveConnServer::Unavailable => {
            None
        }
    }
}

/// Why the `conn` phase needs the host Conn Server: it decides whether an active install other than the verified release may serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnServerUse {
    /// A new Instance's first Conn Server start: only the verified pinned release will do.
    NewInstance,
    /// An Instance whose Conn Server already ran: keeps any complete active install when the Hub has no release.
    ExistingInstance,
}

/// The verified Conn Server a new Instance runs: `<state>/conn-server.json` must hold a valid identity (written only after
/// `app-dev` downloaded, checksummed, installed and activated it) and `<root>/conn-server/current` must resolve to
/// that identity's digest folder. Never falls back to whatever else `current` names.
///
/// # Errors
///
/// `conn.conn_server_release_missing` when no verified release is pinned, `conn.conn_server_release_unverified` when the
/// pinned release is not the installed, active one.
pub(crate) fn require_verified_conn_server(
    root: &Path,
    conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
) -> Result<(String, PathBuf), String> {
    let identity = conn_server.ok_or_else(|| {
        "conn.conn_server_release_missing: the node holds no verified Conn Server release; a new Instance needs the \
         Hub's active Conn Server release (check the Hub's Conn Server storage) installed by an `app-dev` converge"
            .to_owned()
    })?;
    identity
        .validate()
        .map_err(|e| format!("conn.conn_server_release_unverified: {e}"))?;
    match active_conn_server(root) {
        Some((id, binary)) if id == identity.sha256 => Ok((id, binary)),
        active => Err(format!(
            "conn.conn_server_release_unverified: the verified Conn Server release {} is not the active install under \
             {}/{DIR_NAME} (active: {}); converge `app-dev` to download and verify it",
            identity.sha256,
            root.display(),
            active.map_or_else(|| "none".to_owned(), |(id, _)| id),
        )),
    }
}

/// The host Conn Server `purpose` may run, without installing anything.
///
/// A new Instance needs the verified pinned release ([`require_verified_conn_server`]). An existing Instance keeps any
/// complete active install, including a semver folder an earlier agent installed. Nothing ever falls back to an
/// embedded version: without an active install the node fails closed until an `app-dev` converge installs the
/// Hub's approved Conn Server.
///
/// # Errors
///
/// What [`require_verified_conn_server`] returns, for [`ConnServerUse::NewInstance`]. For [`ConnServerUse::ExistingInstance`],
/// `conn.conn_server_release_missing` when no complete Conn Server is active and no verified release is pinned, and
/// `conn.conn_server_release_unverified` when a verified release is pinned but not yet active.
pub(crate) fn resolve_host_conn_server(
    root: &Path,
    conn_server: Option<&orbit_proto::conn_server::ConnServerIdentity>,
    purpose: ConnServerUse,
) -> Result<(String, PathBuf), String> {
    match purpose {
        ConnServerUse::NewInstance => require_verified_conn_server(root, conn_server),
        ConnServerUse::ExistingInstance => match active_conn_server(root) {
            Some(active) => Ok(active),
            None => require_verified_conn_server(root, conn_server),
        },
    }
}

/// The host `<runtime_root>/conn-server/current/conn-server` the `conn` phase runs, as
/// `(active_id, canonical_binary_path)`. Installs nothing: only an `app-dev` converge of the Hub's approved
/// Conn Server release installs one.
///
/// # Errors
///
/// What [`resolve_host_conn_server`] returns.
pub(crate) fn ensure_host_conn_server(
    s: &Settings,
    purpose: ConnServerUse,
) -> Result<(String, String), String> {
    let root = super::root(s);
    let (id, binary) = resolve_host_conn_server(Path::new(&root), s.conn_server.as_ref(), purpose)?;
    Ok((id, binary.to_string_lossy().into_owned()))
}

/// Unpacks a Conn Server `.tar.gz` `archive` into `<root>/conn-server/<id>`, validates all required
/// files, smoke-tests `conn-server --version` (and `node --check sdk-host/index.mjs` when host
/// Node is present), seals permissions, and atomically publishes `<root>/conn-server/<id>`.
///
/// Returns `Ok(true)` if the folder was installed/replaced, or `Ok(false)` if already complete.
pub(in crate::executor::roles) fn install(
    root: &Path,
    id: &str,
    archive: &Path,
) -> Result<bool, String> {
    install_release(root, id, archive, false)
}

/// Only releases staged by this installer may be reused or pruned on standalone hosts.
pub(in crate::executor) fn managed(dir: &Path, id: &str) -> bool {
    is_installed(dir) && owned_release(dir, id)
}

fn owned_release(dir: &Path, id: &str) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let marker = dir.join(".orbit-verified");
    let trusted = |meta: &fs::Metadata| {
        meta.uid() == rustix::process::geteuid().as_raw() && meta.mode() & 0o022 == 0
    };
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && trusted(&m))
        && fs::symlink_metadata(&marker).is_ok_and(|m| m.is_file() && trusted(&m))
        && fs::read(marker).is_ok_and(|bytes| bytes == id.as_bytes())
}

pub(in crate::executor) fn install_standalone(
    root: &Path,
    id: &str,
    archive: &Path,
) -> Result<bool, String> {
    install_release(root, id, archive, true)
}

fn install_release(
    root: &Path,
    id: &str,
    archive: &Path,
    standalone: bool,
) -> Result<bool, String> {
    // Enforce static ELF architecture matching in production Linux builds before executing the
    // staged binary; unit tests exercise `verify_staged_binary_elf` directly alongside shell-stub
    // smoke tests.
    let verify_elf = cfg!(all(target_os = "linux", not(test)));
    install_release_with_elf_check(root, id, archive, standalone, verify_elf)
}

fn install_release_with_elf_check(
    root: &Path,
    id: &str,
    archive: &Path,
    standalone: bool,
    verify_elf: bool,
) -> Result<bool, String> {
    if !stage::plain_name(id) || !is_conn_server_id(id) {
        return Err(format!(
            "Conn Server id {id:?} is not a valid SHA-256 digest, commit SHA or semver"
        ));
    }
    let dir = root.join(DIR_NAME).join(id);
    let io = |what: &str, error: io::Error| format!("Conn Server {id}: {what}: {error}");
    let existing = match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {
            if standalone && !owned_release(&dir, id) {
                return Err("unverified standalone release directory".into());
            }
            if is_installed(&dir) {
                return Ok(false);
            }
            Existing::Replace
        }
        Ok(_) => {
            return Err(format!(
                "Conn Server {id}: {} is not a folder",
                dir.display()
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Existing::Keep,
        Err(error) => return Err(io("read", error)),
    };

    let top = detect_single_top_dir(archive)
        .map_err(|e| format!("the Conn Server {id} archive layout is invalid: {e}"))?;
    let stage = Staged::new(&dir).map_err(|e| io("stage", e))?;
    tarball::unpack_tree_under(
        archive,
        Compression::Gzip,
        &top,
        stage.path(),
        Symlinks::Reject,
    )
    .map_err(|e| format!("the Conn Server {id} archive does not unpack: {e}"))?;

    verify_required_files(stage.path(), id)?;
    if verify_elf && let Some((expected_machine, expected_arch)) = HOST_ELF_TARGET {
        verify_staged_binary_elf(stage.path(), id, expected_machine, expected_arch)?;
    }
    smoke_test(root, stage.path(), id)?;

    if standalone {
        orbit_atomic_file::publish_file(
            &stage.path().join(".orbit-verified"),
            id.as_bytes(),
            0o644,
        )
        .map_err(|e| io("record verified release", e))?;
    }
    stage::seal(stage.path()).map_err(|e| io("set ownership and modes", e))?;
    stage.publish(existing).map_err(|e| io("publish", e))?;
    Ok(true)
}

/// Scans `archive` to verify every entry lies under one single safe top-level directory (stripping
/// leading `./`) and rejects any path traversal (`..`), absolute paths, or multiple top-level
/// entries.
fn detect_single_top_dir(archive: &Path) -> Result<String, String> {
    let file = io::BufReader::new(fs::File::open(archive).map_err(|e| e.to_string())?);
    let gz = flate2::bufread::GzDecoder::new(file);
    let mut tar = tar::Archive::new(gz);
    let mut top_dir: Option<String> = None;

    for (count, entry) in tar.entries().map_err(|e| e.to_string())?.enumerate() {
        if count >= MAX_INSPECT_ENTRIES {
            return Err(format!("more than {MAX_INSPECT_ENTRIES} entries"));
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let path = entry.path().map_err(|e| e.to_string())?;
        let mut normal_parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => normal_parts.push(part),
                Component::CurDir => {}
                _ => {
                    return Err(format!("entry {} leaves the folder", path.display()));
                }
            }
        }
        let Some(first) = normal_parts.first() else {
            // Bare "." directory entry is harmless; anything else is invalid.
            if kind == tar::EntryType::Directory {
                continue;
            }
            return Err(format!("entry {} has no name", path.display()));
        };
        let Some(first_str) = first.to_str() else {
            return Err("top-level folder name is not valid UTF-8".into());
        };
        if !stage::plain_name(first_str) {
            return Err(format!("invalid top-level folder {first_str:?}"));
        }
        if normal_parts.len() == 1 && kind != tar::EntryType::Directory {
            return Err(format!(
                "top-level entry {} is not a folder",
                path.display()
            ));
        }
        match &top_dir {
            None => top_dir = Some(first_str.to_owned()),
            Some(existing) if existing == first_str => {}
            Some(existing) => {
                return Err(format!(
                    "archive has multiple top-level folders ({existing} and {first_str})"
                ));
            }
        }
    }

    top_dir.ok_or_else(|| "archive is empty".to_owned())
}

fn verify_required_files(staged: &Path, id: &str) -> Result<(), String> {
    for &(rel, must_exec) in REQUIRED_FILES {
        let path = staged.join(rel);
        let ok = fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.is_file() && (!must_exec || meta.permissions().mode() & 0o111 != 0)
        });
        if !ok {
            let kind = if must_exec { "executable " } else { "" };
            return Err(format!("the Conn Server {id} archive has no {kind}{rel}"));
        }
    }
    Ok(())
}

/// Verifies the staged `conn-server` binary is a static 64-bit little-endian ELF for the expected
/// Linux host architecture (`x86_64` or `aarch64`) with no `PT_INTERP` program interpreter.
/// Runs before `smoke_test` so cross-arch or dynamically linked binaries are never executed.
fn verify_staged_binary_elf(
    staged: &Path,
    id: &str,
    expected_machine: u16,
    expected_arch: &str,
) -> Result<(), String> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let path = staged.join(BINARY_NAME);
    let mut file =
        fs::File::open(&path).map_err(|e| format!("Conn Server {id}: read binary header: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Conn Server {id}: stat binary: {e}"))?
        .len();
    if file_len < 64 {
        return Err(format!(
            "Conn Server {id}: conn-server is not an ELF executable"
        ));
    }
    let mut header = [0u8; 64];
    file.read_exact(&mut header)
        .map_err(|e| format!("Conn Server {id}: read ELF header: {e}"))?;
    let (e_phoff, e_phentsize, e_phnum) =
        parse_and_check_elf_header(&header, file_len, expected_machine, expected_arch)
            .map_err(|e| format!("Conn Server {id}: {e}"))?;
    let table_len = usize::from(e_phentsize).saturating_mul(usize::from(e_phnum));
    file.seek(SeekFrom::Start(e_phoff))
        .map_err(|e| format!("Conn Server {id}: seek ELF program headers: {e}"))?;
    let mut phdrs = vec![0u8; table_len];
    file.read_exact(&mut phdrs)
        .map_err(|e| format!("Conn Server {id}: read ELF program headers: {e}"))?;
    check_elf_program_headers(&phdrs, e_phentsize, e_phnum)
        .map_err(|e| format!("Conn Server {id}: {e}"))
}

fn parse_and_check_elf_header(
    header: &[u8; 64],
    file_len: u64,
    expected_machine: u16,
    expected_arch: &str,
) -> Result<(u64, u16, u16), String> {
    if header[0..4] != ELF_MAGIC {
        return Err("conn-server is not an ELF executable".into());
    }
    if header[4] != ELF_CLASS_64 || header[5] != ELF_DATA_LSB {
        return Err("conn-server is not a 64-bit little-endian ELF".into());
    }
    let e_type = u16::from_le_bytes([header[16], header[17]]);
    if e_type != ELF_TYPE_EXEC && e_type != ELF_TYPE_DYN {
        return Err(format!(
            "conn-server ELF type {e_type} is not an executable"
        ));
    }
    let e_machine = u16::from_le_bytes([header[18], header[19]]);
    if e_machine != expected_machine {
        return Err(format!(
            "conn-server ELF machine {e_machine} does not match host architecture {expected_arch}"
        ));
    }
    let e_phoff = u64::from_le_bytes([
        header[32], header[33], header[34], header[35], header[36], header[37], header[38],
        header[39],
    ]);
    let e_phentsize = u16::from_le_bytes([header[54], header[55]]);
    let e_phnum = u16::from_le_bytes([header[56], header[57]]);
    let table_len = u64::from(e_phentsize).checked_mul(u64::from(e_phnum));
    let table_end = table_len.and_then(|len| e_phoff.checked_add(len));
    if e_phnum == 0
        || e_phentsize < 56
        || e_phoff < 64
        || table_len.is_none_or(|len| len > MAX_ELF_PHDR_BYTES)
        || table_end.is_none_or(|end| end > file_len)
    {
        return Err("conn-server ELF program headers are missing or invalid".into());
    }
    Ok((e_phoff, e_phentsize, e_phnum))
}

fn check_elf_program_headers(phdrs: &[u8], e_phentsize: u16, e_phnum: u16) -> Result<(), String> {
    let stride = usize::from(e_phentsize);
    for i in 0..usize::from(e_phnum) {
        let off = i * stride;
        let p_type =
            u32::from_le_bytes([phdrs[off], phdrs[off + 1], phdrs[off + 2], phdrs[off + 3]]);
        if p_type == ELF_PT_INTERP {
            return Err("conn-server is dynamically linked (names a program interpreter)".into());
        }
    }
    Ok(())
}

fn find_host_node(root: &Path) -> Option<PathBuf> {
    [root.join("bin/node"), root.join("node/current/bin/node")]
        .into_iter()
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn smoke_test(root: &Path, staged: &Path, id: &str) -> Result<(), String> {
    let scratch = tempfile::Builder::new()
        .prefix("orbit-conn-server-check-")
        .tempdir()
        .map_err(|e| format!("Conn Server {id}: scratch home: {e}"))?;
    let home = scratch.path();
    let binary = staged.join(BINARY_NAME);
    let output = super::tools::run_unpacked(|| {
        let mut command = BoundedCommand::new(&binary, SMOKE_CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", CHECK_PATH)
            .env("HOME", home)
            .env("TMPDIR", home)
            .current_dir(home)
            .discard_stderr();
        command
    })
    .map_err(|_| format!("Conn Server {id} conn-server --version does not run"))?;
    if !output.success() || output.stdout_lossy().trim().is_empty() {
        return Err(format!("Conn Server {id} conn-server --version failed"));
    }

    if let Some(node) = find_host_node(root) {
        let sdk_entry = staged.join("sdk-host/index.mjs");
        let check = super::tools::run_unpacked(|| {
            let mut command = BoundedCommand::new(&node, SMOKE_CHECK_LIMIT);
            command
                .args(["--check"])
                .arg(&sdk_entry)
                .env_clear()
                .env("PATH", CHECK_PATH)
                .env("HOME", home)
                .env("TMPDIR", home)
                .current_dir(home);
            command
        })
        .map_err(|_| format!("Conn Server {id} sdk-host syntax check failed to start"))?;
        if !check.success() {
            let tail = orbit_redact::redact_tail(&check.stderr_lossy(), 5);
            return Err(format!(
                "Conn Server {id} sdk-host syntax check failed: {tail}"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::Step;
    use flate2::Compression as GzCompression;
    use flate2::write::GzEncoder;

    fn build_tarball(
        dir: &Path,
        name: &str,
        add: impl FnOnce(&mut tar::Builder<GzEncoder<fs::File>>),
    ) -> PathBuf {
        let path = dir.join(name);
        let gz = GzEncoder::new(fs::File::create(&path).unwrap(), GzCompression::fast());
        let mut builder = tar::Builder::new(gz);
        add(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn append_file(
        builder: &mut tar::Builder<GzEncoder<fs::File>>,
        path: &str,
        mode: u32,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        builder.append_data(&mut header, path, body).unwrap();
    }

    fn valid_conn_server_tarball(dir: &Path, top: &str) -> PathBuf {
        conn_server_build(dir, "conn-server.tar.gz", top, "0.7.7")
    }

    /// A complete Conn Server archive whose binary prints `build`: two builds of one version differ only there.
    fn conn_server_build(dir: &Path, file: &str, top: &str, build: &str) -> PathBuf {
        build_tarball(dir, file, |b| {
            append_file(
                b,
                &format!("{top}/conn-server"),
                0o755,
                format!("#!/bin/sh\necho 'conn-server {build}'\n").as_bytes(),
            );
            append_file(b, &format!("{top}/chrome.json"), 0o644, b"{}");
            append_file(
                b,
                &format!("{top}/sdk-host/index.mjs"),
                0o644,
                b"export const ok = true;\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/drivers/claude.mjs"),
                0o644,
                b"export default {};\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
                0o644,
                b"{\"name\":\"@anthropic-ai/claude-agent-sdk\",\"version\":\"0.1.0\"}",
            );
        })
    }

    fn sha256_of(path: &Path) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(fs::read(path).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn identity(sha256: &str) -> orbit_proto::conn_server::ConnServerIdentity {
        orbit_proto::conn_server::ConnServerIdentity {
            commit: "c".repeat(40),
            sha256: sha256.to_owned(),
            bytes: 1024,
        }
    }

    #[test]
    fn url_less_seed_survives_until_the_conn_server_is_published() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtime");
        let cache = tmp.path().join("runtime-parts");
        fs::create_dir(&cache).unwrap();
        let archive = valid_conn_server_tarball(tmp.path(), "conn-server");
        let mut pin = identity(&sha256_of(&archive));
        pin.bytes = fs::metadata(&archive).unwrap().len();
        let seed = cache.join(&pin.sha256);
        fs::rename(archive, &seed).unwrap();
        let reclaim = || super::super::reclaim_parts(&root, &cache, &[Some(&pin)]);
        reclaim();
        assert!(seed.is_file());
        let fetch = || {
            crate::executor::roles::runner::fetch_conn_server(
                &root,
                &pin.sha256,
                &pin.sha256,
                pin.bytes,
                None,
                &seed,
            )
        };
        assert_eq!(fetch(), Ok(false));
        assert_eq!(install(&root, &pin.sha256, &seed), Ok(true));
        reclaim();
        assert!(!seed.exists());
        assert_eq!(fetch(), Ok(false));
        assert_eq!(install(&root, &pin.sha256, &seed), Ok(false));
    }

    #[test]
    fn conn_server_installs_keyed_by_sha256_digest_do_not_collide_or_prune() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let cache_dir = tmp.path().join("cache");
        fs::create_dir_all(&cache_dir).unwrap();
        // Two builds from different commits that both call themselves 0.7.7, plus a third nothing uses.
        let top = "conn-server-0.7.7-linux-x64";
        let first = conn_server_build(tmp.path(), "first.tar.gz", top, "0.7.7 (commit 1)");
        let second = conn_server_build(tmp.path(), "second.tar.gz", top, "0.7.7 (commit 2)");
        let unused = conn_server_build(tmp.path(), "unused.tar.gz", top, "0.7.7 (commit 3)");
        let (first_id, second_id, unused_id) =
            (sha256_of(&first), sha256_of(&second), sha256_of(&unused));
        assert_ne!(first_id, second_id);
        for id in [&first_id, &second_id, &unused_id] {
            assert!(is_conn_server_id(id), "{id}");
        }

        // The app-dev plan keys fetch, unpack and `current` by the verified archive digest, never the version.
        let mut s = crate::executor::roles::tests::settings("orbit");
        s.conn_server = Some(identity(&second_id));
        let steps = crate::executor::roles::install("app-dev", &s);
        assert!(steps.iter().any(|st| matches!(
            st,
            Step::FetchConnServer { id, sha256, .. } if id == &second_id && sha256 == &second_id
        )));
        assert!(steps.iter().any(|st| matches!(
            st,
            Step::RuntimeConnServer { id, .. } if id == &second_id
        )));
        assert!(steps.iter().any(|st| matches!(
            st,
            Step::Link { path, target } if path == "/opt/orbit-runtime/conn-server/current" && target == &second_id
        )));

        // Same version, different bytes: each build gets its own folder and neither replaces the other.
        assert_eq!(install(&root, &first_id, &first), Ok(true));
        assert_eq!(install(&root, &second_id, &second), Ok(true));
        assert_eq!(install(&root, &unused_id, &unused), Ok(true));
        assert_eq!(install(&root, &first_id, &first), Ok(false));
        for id in [&first_id, &second_id, &unused_id] {
            assert!(conn_server_installed(&root, id), "{id}");
        }
        let version =
            |id: &str| fs::read_to_string(root.join(DIR_NAME).join(id).join(BINARY_NAME)).unwrap();
        assert!(version(&first_id).contains("commit 1"));
        assert!(version(&second_id).contains("commit 2"));

        std::os::unix::fs::symlink(&second_id, root.join(DIR_NAME).join("current")).unwrap();
        let (active, binary) = active_conn_server(&root).unwrap();
        assert_eq!(active, second_id);
        assert_eq!(
            binary,
            fs::canonicalize(root.join(DIR_NAME).join(&second_id).join(BINARY_NAME)).unwrap()
        );
        assert_eq!(
            require_verified_conn_server(&root, Some(&identity(&second_id))).map(|(id, _)| id),
            Ok(second_id.clone())
        );

        // A running server still executes the first build: prune keeps it, the active digest and `current`, and
        // reclaims only the unreferenced digest.
        let proc_dir = tmp.path().join("proc");
        let pid_dir = proc_dir.join("4242");
        fs::create_dir_all(&pid_dir).unwrap();
        std::os::unix::fs::symlink(
            root.join(DIR_NAME).join(&first_id).join(BINARY_NAME),
            pid_dir.join("exe"),
        )
        .unwrap();
        let no_incus = tmp.path().join("no-incus");
        let keep = super::super::Layout::of_dev(&s.runtimes(), s.conn_server.as_ref());
        assert_eq!(keep.conn_server.as_deref(), Some(second_id.as_str()));
        assert_eq!(
            super::super::prune_with(
                &root,
                &keep,
                &proc_dir,
                &no_incus.join("unix.socket"),
                &no_incus
            ),
            Ok(true)
        );
        assert!(conn_server_installed(&root, &first_id));
        assert!(conn_server_installed(&root, &second_id));
        assert!(!root.join(DIR_NAME).join(&unused_id).exists());
        assert_eq!(active_conn_server(&root).map(|(id, _)| id), Some(second_id));
    }

    #[test]
    fn conn_server_id_accepts_digest_commit_sha_and_semver_only() {
        assert!(is_conn_server_id(&"b".repeat(64)));
        assert!(is_conn_server_id(&"a".repeat(40)));
        assert!(is_conn_server_id("0.7.3"));
        assert!(is_conn_server_id("0.7.7-rc.1"));
        for bad in [
            "",
            "current",
            ".stage",
            &"A".repeat(40),
            &"a".repeat(39),
            &"b".repeat(63),
            &"b".repeat(65),
            &"B".repeat(64),
            &format!("{}g", "b".repeat(63)),
            "0.7",
            "v0.7.3",
            "../0.7.3",
        ] {
            assert!(!is_conn_server_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn install_unpacks_validates_seals_and_is_idempotent() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let archive = valid_conn_server_tarball(tmp.path(), "conn-server-0.7.7-linux-x64");
        let sha = "a".repeat(40);

        assert_eq!(install(&root, &sha, &archive), Ok(true));
        let dest = root.join("conn-server").join(&sha);
        assert!(is_installed(&dest));
        assert_eq!(
            fs::metadata(dest.join("conn-server"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        // Repeat is a no-op.
        assert_eq!(install(&root, &sha, &archive), Ok(false));

        // Flipping `current` resolves cleanly.
        std::os::unix::fs::symlink(&sha, root.join("conn-server/current")).unwrap();
        let (active_id, active_bin) = active_conn_server(&root).unwrap();
        assert_eq!(active_id, sha);
        assert_eq!(
            active_bin,
            fs::canonicalize(dest.join("conn-server")).unwrap()
        );
    }

    #[test]
    fn install_rejects_symlinks_missing_files_multiple_top_dirs_and_traversal() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");

        // Symlink inside tarball is rejected.
        let symlink_tar = build_tarball(tmp.path(), "symlink.tar.gz", |b| {
            append_file(
                b,
                "conn-server-0.7.7-linux-x64/conn-server",
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "conn-server-0.7.7-linux-x64/evil", "/etc/passwd")
                .unwrap();
        });
        let err = install(&root, "0.7.7", &symlink_tar).unwrap_err();
        assert!(err.contains("Symlink"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Missing required file (`sdk-host/index.mjs`) is rejected and leaves nothing published.
        let missing_tar = build_tarball(tmp.path(), "missing.tar.gz", |b| {
            append_file(
                b,
                "conn-server-0.7.7-linux-x64/conn-server",
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            append_file(b, "conn-server-0.7.7-linux-x64/chrome.json", 0o644, b"{}");
        });
        let err = install(&root, "0.7.7", &missing_tar).unwrap_err();
        assert!(err.contains("sdk-host/index.mjs"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Multiple top-level dirs rejected.
        let multi_tar = build_tarball(tmp.path(), "multi.tar.gz", |b| {
            append_file(b, "dir-a/conn-server", 0o755, b"#!/bin/sh\necho ok\n");
            append_file(b, "dir-b/chrome.json", 0o644, b"{}");
        });
        let err = install(&root, "0.7.7", &multi_tar).unwrap_err();
        assert!(err.contains("multiple top-level folders"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Path traversal rejected.
        let traversal_tar = build_tarball(tmp.path(), "traversal.tar.gz", |b| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..15].copy_from_slice(b"../escaped-file");
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            b.append(&header, &b"x"[..]).unwrap();
        });
        let err = install(&root, "0.7.7", &traversal_tar).unwrap_err();
        assert!(err.contains("leaves the folder"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());
    }

    #[test]
    fn install_runs_node_syntax_check_when_host_node_exists() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let node = root.join("bin/node");
        fs::create_dir_all(node.parent().unwrap()).unwrap();
        // Stub node that fails when `--check` is passed a file containing "SYNTAX_ERR".
        fs::write(
            &node,
            "#!/bin/sh\nif [ \"$1\" = --check ] && grep -q SYNTAX_ERR \"$2\"; then echo 'bad syntax' >&2; exit 1; fi\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();

        let bad_js = build_tarball(tmp.path(), "bad-js.tar.gz", |b| {
            let top = "conn-server-0.7.7-linux-x64";
            append_file(
                b,
                &format!("{top}/conn-server"),
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            append_file(b, &format!("{top}/chrome.json"), 0o644, b"{}");
            append_file(
                b,
                &format!("{top}/sdk-host/index.mjs"),
                0o644,
                b"SYNTAX_ERR\n",
            );
            append_file(b, &format!("{top}/sdk-host/drivers/claude.mjs"), 0o644, b"");
            append_file(
                b,
                &format!("{top}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
                0o644,
                b"{}",
            );
        });
        let err = install(&root, "0.7.7", &bad_js).unwrap_err();
        assert!(err.contains("sdk-host syntax check failed"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        let good = valid_conn_server_tarball(tmp.path(), "conn-server-0.7.7-linux-x64");
        assert_eq!(install(&root, "0.7.7", &good), Ok(true));
    }

    fn minimal_static_elf(machine: u16, dynamic: bool) -> Vec<u8> {
        let phnum: u16 = if dynamic { 2 } else { 1 };
        let mut buf = vec![0u8; 64 + usize::from(phnum) * 56];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELF_CLASS_64;
        buf[5] = ELF_DATA_LSB;
        buf[6] = 1;
        buf[16..18].copy_from_slice(&ELF_TYPE_DYN.to_le_bytes());
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[32..40].copy_from_slice(&64u64.to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes());
        buf[54..56].copy_from_slice(&56u16.to_le_bytes());
        buf[56..58].copy_from_slice(&phnum.to_le_bytes());
        // PT_LOAD = 1
        buf[64..68].copy_from_slice(&1u32.to_le_bytes());
        if dynamic {
            buf[120..124].copy_from_slice(&ELF_PT_INTERP.to_le_bytes());
        }
        buf
    }

    #[test]
    fn verify_staged_binary_elf_enforces_matching_static_arch_and_refuses_cross_arch() {
        let tmp = tempfile::tempdir().unwrap();
        let write_bin = |bytes: &[u8]| {
            let p = tmp.path().join(BINARY_NAME);
            fs::write(&p, bytes).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };

        // Static x86_64 passes x86_64, fails aarch64.
        write_bin(&minimal_static_elf(ELF_MACHINE_X86_64, false));
        assert_eq!(
            verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_X86_64, "x86_64"),
            Ok(())
        );
        let err = verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_AARCH64, "aarch64")
            .unwrap_err();
        assert!(
            err.contains("does not match host architecture aarch64"),
            "{err}"
        );

        // Static aarch64 passes aarch64, fails x86_64.
        write_bin(&minimal_static_elf(ELF_MACHINE_AARCH64, false));
        assert_eq!(
            verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_AARCH64, "aarch64"),
            Ok(())
        );
        let err = verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_X86_64, "x86_64")
            .unwrap_err();
        assert!(
            err.contains("does not match host architecture x86_64"),
            "{err}"
        );

        // Dynamic binaries (PT_INTERP) are rejected for both arches.
        write_bin(&minimal_static_elf(ELF_MACHINE_AARCH64, true));
        let err = verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_AARCH64, "aarch64")
            .unwrap_err();
        assert!(err.contains("dynamically linked"), "{err}");

        // Non-ELF (shell script / Mach-O) is rejected.
        write_bin(b"#!/bin/sh\necho conn-server 0.7.7\n");
        let err = verify_staged_binary_elf(tmp.path(), "0.7.7", ELF_MACHINE_AARCH64, "aarch64")
            .unwrap_err();
        assert!(err.contains("not an ELF"), "{err}");
    }
}
