//! The shared tools of the runtime folder, each built from its pinned download:
//!
//! - `composer/<version>/composer.phar`
//! - `node/<version>/{bin/node,bin/npm,bin/npx,lib,...}`, the Node.js release without its top folder
//! - `vp/<version>/{vp,vp-install-lock.yaml,...}`, the Vite+ release archive
//! - `vite-plus/<vp-home-id>`, the read-only Vite+ home
//! - `nats-server/<version>/{nats-server,LICENSE,README.md}`, the pinned `nats-server` release without its top folder,
//!   which development Instances' live NATS tests run (`ORBIT_TEST_NATS_SERVER`); no broker runs from it
//! - `actionlint/<version>/{actionlint,LICENSE.txt,README.md,docs,man}`, the pinned `actionlint` release
//!   ([`super::ACTIONLINT`]), which development Instances' task checks lint workflows with, as CI does
//! - `mold/<version>/bin/{mold,ld.mold}` and `cargo-nextest/<version>/cargo-nextest` for Linux task checks
//! - `sccache/<version>/sccache`, the pinned `sccache` release without its top folder, which development Instances' Rust
//!   builds run `rustc` through
//! - `chrome-headless-shell/<version>/{chrome-headless-shell,*.so,*.pak,locales,...}`, the pinned Chrome for Testing
//!   `chrome-headless-shell` release ([`super::CHROME_HEADLESS_SHELL`]) without its top folder, which development
//!   Instances' annotation overlay browser tests run (`CONN_OVERLAY_TEST_CHROME`). It is never run on the node: it
//!   needs graphics and accessibility libraries only a development image installs, so the archive's pinned digest
//!   proves its version and the unpack proves an ELF executable `chrome-headless-shell`
//!
//! Releases unpack under a sibling staging name and are renamed into place last ([`super::stage`]),
//! so a version folder that exists is complete and a failure leaves the live one as it was.
//!
//! The Vite+ home is `vp`'s own setup from the pinned release archive: it installs `vite-plus` from the archive's
//! `vp-install-lock.yaml` with the pnpm version the binary pins, run by the pinned Node, which is also the home's
//! default. `vp` writes the home's own path into the links it makes, so the home is built at that path and `.complete`,
//! written last after every check passed, marks it whole; a failure removes it. Its folder name follows the `vp` and
//! Node pins, so a new pin builds a new home beside the live one and `vite-plus-home` flips only once it is whole. Once
//! the home runs, its bundled Node becomes a link to `node/<version>` when the two are the same files, so the node
//! keeps one unpacked Node.
//!
//! A home without `.complete` that nothing uses is an interrupted build and starts over. One that something still
//! serves or uses ([`super::vp_home_use`], by the prune's rules, and in use whenever that cannot be read) is never
//! removed or set up again: it gets `.complete` back only when it proves whole by reading it and running its Node's
//! `--version` (never `vp`, which writes into the home), and otherwise the step fails and leaves it as it is.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Compression, Symlinks};
use orbit_agent_tools::zip;
use orbit_command::BoundedCommand;
use orbit_proto::role_settings::LinuxArchitecture;

use super::stage::{self, Existing, Staged};
use super::{Download, Inspect};

/// How long `vp`'s setup may run: it downloads `vite-plus` and its packages through the egress proxy.
const SETUP_LIMIT: Duration = Duration::from_secs(900);
/// How long one quick `node` or `vp env` command may run.
const CHECK_LIMIT: Duration = Duration::from_secs(120);
/// The `PATH` every vendor command runs with: system folders only, never the runtime's own.
const TOOL_PATH: &str = "/usr/bin:/bin";
/// The most bytes the `chrome-headless-shell` release may unpack to; 157.0.8103.78 unpacks to about 276 MiB.
const MAX_CHROME_BYTES: u64 = 1024 * 1024 * 1024;
/// The marker the Vite+ home writes last, once it is whole.
const COMPLETE: &str = ".complete";

/// One shared tool of the runtime folder, built from its pinned download ([`install`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tool {
    /// The Composer PHAR at `<root>/composer/<version>/composer.phar`.
    Composer {
        root: String,
        version: String,
        phar: Download,
    },
    /// The Node.js release `.tar.xz` unpacked at `<root>/node/<version>`, with executable `node`, `npm` and `npx`.
    Node {
        root: String,
        version: String,
        arch: LinuxArchitecture,
        archive: Download,
    },
    /// The Vite+ release `.tar.gz` unpacked at `<root>/vp/<version>`, with an executable `vp`.
    Vp {
        root: String,
        version: String,
        archive: Download,
    },
    /// The Vite+ home `<root>/vite-plus/<id>`, set up by `<root>/vp/<vp_version>/vp` with the Node.js release
    /// `node_archive`, which is also `<root>/node/<node_version>`.
    ViteHome {
        root: String,
        id: String,
        node_version: String,
        arch: LinuxArchitecture,
        node_archive: Download,
        vp_version: String,
    },
    /// The `nats-server` release `.tar.gz` ([`orbit_proto::nats::ServerBinary::pinned_for`]) unpacked at
    /// `<root>/nats-server/<version>`, with an executable `nats-server` that reports `version`.
    NatsServer {
        root: String,
        version: String,
        arch: LinuxArchitecture,
        archive: Download,
    },
    /// The `actionlint` release `.tar.gz` ([`super::ACTIONLINT`]) unpacked at `<root>/actionlint/<version>`, with an
    /// executable `actionlint` that reports `version`.
    Actionlint {
        root: String,
        version: String,
        archive: Download,
    },
    Mold {
        root: String,
        version: String,
        arch: LinuxArchitecture,
        archive: Download,
    },
    CargoNextest {
        root: String,
        version: String,
        archive: Download,
    },
    Sccache {
        root: String,
        version: String,
        arch: LinuxArchitecture,
        archive: Download,
    },
    /// The `chrome-headless-shell` release `.zip` ([`super::CHROME_HEADLESS_SHELL`]) unpacked at
    /// `<root>/chrome-headless-shell/<version>` without its top folder, with an executable ELF `chrome-headless-shell`.
    ChromeHeadlessShell {
        root: String,
        version: String,
        arch: LinuxArchitecture,
        archive: Download,
    },
}

impl Tool {
    /// The name steps describe it by.
    pub fn describe(&self) -> String {
        match self {
            Self::Composer { version, .. } => format!("runtime composer {version}"),
            Self::Node { version, .. } => format!("runtime node {version}"),
            Self::Vp { version, .. } => format!("runtime vp {version}"),
            Self::ViteHome { id, .. } => format!("runtime vite-plus home {id}"),
            Self::NatsServer { version, .. } => format!("runtime nats-server {version}"),
            Self::Actionlint { version, .. } => format!("runtime actionlint {version}"),
            Self::Mold { version, .. } => format!("runtime mold {version}"),
            Self::CargoNextest { version, .. } => format!("runtime cargo-nextest {version}"),
            Self::Sccache { version, .. } => format!("runtime sccache {version}"),
            Self::ChromeHeadlessShell { version, .. } => {
                format!("runtime chrome-headless-shell {version}")
            }
        }
    }

    /// The runtime root and the download it builds from: the paths a change marks.
    pub fn input(&self) -> (&str, &Download) {
        match self {
            Self::Composer { root, phar, .. } => (root, phar),
            Self::Node { root, archive, .. }
            | Self::Vp { root, archive, .. }
            | Self::NatsServer { root, archive, .. }
            | Self::Actionlint { root, archive, .. }
            | Self::Mold { root, archive, .. }
            | Self::CargoNextest { root, archive, .. }
            | Self::Sccache { root, archive, .. }
            | Self::ChromeHeadlessShell { root, archive, .. } => (root, archive),
            Self::ViteHome {
                root, node_archive, ..
            } => (root, node_archive),
        }
    }
}

/// Builds `tool` unless it is already whole. Returns whether it changed anything.
///
/// # Errors
///
/// Fails, leaving every live version folder and home as it was, when a download does not unpack safely, lacks a
/// required file, runs another version, when `vp`'s setup fails or yields another home, or when publishing fails.
pub(in crate::executor::roles) fn install(tool: &Tool) -> Result<bool, String> {
    install_with(tool, &Inspect::system())
}

/// As [`install`], reading what uses a Vite+ home from `inspect`.
pub(super) fn install_with(tool: &Tool, inspect: &Inspect) -> Result<bool, String> {
    install_from(tool, inspect, None)
}

/// Only a Node verified and published in this batch can replace the second archive extraction.
/// A previous install may have drifted, even if its version directory still exists.
pub(in crate::executor::roles) fn install_in_batch(
    tool: &Tool,
    fresh_node: &mut Option<Tool>,
) -> Result<bool, String> {
    let changed = install_from(tool, &Inspect::system(), fresh_node.as_ref())?;
    if matches!(tool, Tool::Node { .. }) {
        *fresh_node = changed.then(|| tool.clone());
    }
    Ok(changed)
}

fn install_from(tool: &Tool, inspect: &Inspect, fresh_node: Option<&Tool>) -> Result<bool, String> {
    match tool {
        Tool::Composer {
            root,
            version,
            phar,
        } => composer(Path::new(root), version, phar),
        Tool::Node {
            root,
            version,
            arch,
            archive,
        } => node(Path::new(root), version, *arch, archive),
        Tool::Vp {
            root,
            version,
            archive,
        } => vp(Path::new(root), version, archive),
        Tool::ViteHome {
            root,
            id,
            node_version,
            arch,
            node_archive,
            vp_version,
        } => {
            let fresh = matches!(fresh_node, Some(Tool::Node { root: dir, version, arch: node_arch, archive })
                if dir == root && version == node_version && node_arch == arch && archive == node_archive);
            vite_home(
                Path::new(root),
                id,
                node_version,
                (!fresh).then_some((node_archive, *arch)),
                vp_version,
                inspect,
            )
        }
        Tool::NatsServer {
            root,
            version,
            arch,
            archive,
        } => nats_server(Path::new(root), version, *arch, archive),
        Tool::Actionlint {
            root,
            version,
            archive,
        } => actionlint(Path::new(root), version, archive),
        Tool::Mold {
            root,
            version,
            arch,
            archive,
        } => mold(Path::new(root), version, *arch, archive),
        Tool::CargoNextest {
            root,
            version,
            archive,
        } => cargo_nextest(Path::new(root), version, archive),
        Tool::Sccache {
            root,
            version,
            arch,
            archive,
        } => sccache(Path::new(root), version, *arch, archive),
        Tool::ChromeHeadlessShell {
            root,
            version,
            arch,
            archive,
        } => chrome_headless_shell(Path::new(root), version, *arch, archive),
    }
}

/// `name` is one plain path part that is no hidden or staging name.
fn plain_name(what: &str, name: &str) -> Result<(), String> {
    let parts: Vec<Component<'_>> = Path::new(name).components().collect();
    if matches!(parts.as_slice(), [Component::Normal(_)]) && !name.starts_with('.') {
        Ok(())
    } else {
        Err(format!("{what} {name:?} is no folder name"))
    }
}

/// The version folder `<root>/<tool>/<version>`, or `None` when it already exists and so is complete.
fn version_dir(
    root: &Path,
    tool: &str,
    label: &str,
    version: &str,
) -> Result<Option<PathBuf>, String> {
    plain_name(&format!("{label} version"), version)?;
    let dir = root.join(tool).join(version);
    if fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
        return Ok(None);
    }
    Ok(Some(dir))
}

fn io_error(label: &str, version: &str, what: &str) -> impl Fn(io::Error) -> String {
    let prefix = format!("{label} {version}: {what}");
    move |error| format!("{prefix}: {error}")
}

/// Seals the staging folder and renames it into place.
fn publish(stage: Staged, label: &str, version: &str) -> Result<bool, String> {
    stage::seal(stage.path()).map_err(io_error(label, version, "set ownership and modes"))?;
    stage
        .publish(Existing::Keep)
        .map_err(io_error(label, version, "publish"))?;
    Ok(true)
}

/// Whether `path` is an executable regular file once links inside the folder are followed.
fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

fn composer(root: &Path, version: &str, phar: &Download) -> Result<bool, String> {
    const LABEL: &str = "Composer";
    let Some(dir) = version_dir(root, "composer", LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    let phar = phar.obtain()?;
    let installed = stage.path().join("composer.phar");
    fs::copy(phar, &installed).map_err(io_error(LABEL, version, "install"))?;
    fs::set_permissions(&installed, fs::Permissions::from_mode(0o755))
        .map_err(io_error(LABEL, version, "install"))?;
    publish(stage, LABEL, version)
}

/// The top folder of the Node.js release archive for `arch`, which unpacking leaves out.
pub(super) fn node_top(version: &str, arch: LinuxArchitecture) -> String {
    let target = match arch {
        LinuxArchitecture::X86_64 => "linux-x64",
        LinuxArchitecture::Aarch64 => "linux-arm64",
    };
    format!("node-v{version}-{target}")
}

/// Unpacks the Node.js release `archive` into the empty folder `into` and checks that it is Node `version`, with an
/// executable `node`, `npm` and `npx`.
fn unpack_node(
    archive: &Path,
    version: &str,
    arch: LinuxArchitecture,
    into: &Path,
) -> Result<(), String> {
    tarball::unpack_tree_under(
        archive,
        Compression::Xz,
        &node_top(version, arch),
        into,
        Symlinks::AllowInRoot,
    )
    .map_err(|e| format!("the Node {version} archive does not unpack: {e}"))?;
    for bin in ["node", "npm", "npx"] {
        if !executable(&into.join("bin").join(bin)) {
            return Err(format!("Node {version} has no executable {bin}"));
        }
    }
    let got = run_node(&into.join("bin/node"), version)?;
    if got != format!("v{version}") {
        return Err(format!("the Node {version} archive holds Node {got}"));
    }
    Ok(())
}

pub(super) use super::stage::run_unpacked;

/// Runs `node --version` with an empty environment and a scratch home.
fn run_node(node: &Path, version: &str) -> Result<String, String> {
    let scratch = scratch_home().map_err(|e| format!("Node {version}: scratch home: {e}"))?;
    let output = run_unpacked(|| {
        let mut command = BoundedCommand::new(node, CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", TOOL_PATH)
            .env("HOME", scratch.path())
            .env("TMPDIR", scratch.path())
            .current_dir(scratch.path())
            .discard_stderr();
        command
    })
    .map_err(|_| format!("Node {version} does not run"))?;
    if !output.success() {
        return Err(format!("Node {version} does not run"));
    }
    Ok(output.stdout_lossy().trim_end().to_owned())
}

fn node(
    root: &Path,
    version: &str,
    arch: LinuxArchitecture,
    archive: &Download,
) -> Result<bool, String> {
    const LABEL: &str = "Node";
    let Some(dir) = version_dir(root, "node", LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    unpack_node(archive.obtain()?, version, arch, stage.path())?;
    publish(stage, LABEL, version)
}

fn vp(root: &Path, version: &str, archive: &Download) -> Result<bool, String> {
    const LABEL: &str = "vp";
    let Some(dir) = version_dir(root, "vp", LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    tarball::unpack_tree(archive.obtain()?, stage.path(), Symlinks::Reject)
        .map_err(|e| format!("the vp {version} archive does not unpack: {e}"))?;
    let binary = stage.path().join("vp");
    if !fs::symlink_metadata(&binary)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    {
        return Err(format!("the vp {version} archive has no executable vp"));
    }
    publish(stage, LABEL, version)
}

/// Unpacks the `nats-server` release `archive` without its top folder and proves its `--version` is `version`.
fn nats_server(
    root: &Path,
    version: &str,
    arch: LinuxArchitecture,
    archive: &Download,
) -> Result<bool, String> {
    const LABEL: &str = "nats-server";
    let Some(dir) = version_dir(root, "nats-server", LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    tarball::unpack_tree_under(
        archive.obtain()?,
        Compression::Gzip,
        &crate::executor::roles::nats::release_folder(version, arch),
        stage.path(),
        Symlinks::Reject,
    )
    .map_err(|e| format!("the nats-server {version} archive does not unpack: {e}"))?;
    let stdout = staged_version(stage.path(), LABEL, version)?;
    let got = stdout.trim_end();
    if got != format!("nats-server: v{version}") {
        return Err(format!("the nats-server {version} archive holds {got}"));
    }
    publish(stage, LABEL, version)
}

/// Unpacks the `actionlint` release `archive`, whose files have no top folder, and proves the first line of its
/// `--version` is `version`.
fn actionlint(root: &Path, version: &str, archive: &Download) -> Result<bool, String> {
    const LABEL: &str = "actionlint";
    let Some(dir) = version_dir(root, "actionlint", LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    tarball::unpack_tree(archive.obtain()?, stage.path(), Symlinks::Reject)
        .map_err(|e| format!("the actionlint {version} archive does not unpack: {e}"))?;
    let stdout = staged_version(stage.path(), LABEL, version)?;
    let got = stdout.lines().next().unwrap_or_default();
    if got != version {
        return Err(format!("the actionlint {version} archive holds {got}"));
    }
    publish(stage, LABEL, version)
}

fn mold(
    root: &Path,
    version: &str,
    arch: LinuxArchitecture,
    archive: &Download,
) -> Result<bool, String> {
    const LABEL: &str = "mold";
    let Some(dir) = version_dir(root, LABEL, LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    let folder = match arch {
        LinuxArchitecture::X86_64 => format!("mold-{version}-x86_64-linux"),
        LinuxArchitecture::Aarch64 => format!("mold-{version}-aarch64-linux"),
    };
    tarball::unpack_tree_under(
        archive.obtain()?,
        Compression::Gzip,
        &folder,
        stage.path(),
        Symlinks::AllowInRoot,
    )
    .map_err(|e| format!("the mold {version} archive does not unpack: {e}"))?;
    let bin = stage.path().join("bin");
    if fs::read_link(bin.join("ld.mold")).as_deref().ok() != Some(Path::new("mold")) {
        return Err(format!("the mold {version} archive lacks ld.mold -> mold"));
    }
    verify_rust_tool(&bin, LABEL, version)?;
    publish(stage, LABEL, version)
}

fn cargo_nextest(root: &Path, version: &str, archive: &Download) -> Result<bool, String> {
    const LABEL: &str = "cargo-nextest";
    let Some(dir) = version_dir(root, LABEL, LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    tarball::unpack_tree(archive.obtain()?, stage.path(), Symlinks::Reject)
        .map_err(|e| format!("the cargo-nextest {version} archive does not unpack: {e}"))?;
    verify_rust_tool(stage.path(), LABEL, version)?;
    publish(stage, LABEL, version)
}

fn sccache(
    root: &Path,
    version: &str,
    arch: LinuxArchitecture,
    archive: &Download,
) -> Result<bool, String> {
    const LABEL: &str = "sccache";
    let Some(dir) = version_dir(root, LABEL, LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    let folder = match arch {
        LinuxArchitecture::X86_64 => format!("sccache-v{version}-x86_64-unknown-linux-musl"),
        LinuxArchitecture::Aarch64 => format!("sccache-v{version}-aarch64-unknown-linux-musl"),
    };
    tarball::unpack_tree_under(
        archive.obtain()?,
        Compression::Gzip,
        &folder,
        stage.path(),
        Symlinks::Reject,
    )
    .map_err(|e| format!("the sccache {version} archive does not unpack: {e}"))?;
    verify_rust_tool(stage.path(), LABEL, version)?;
    publish(stage, LABEL, version)
}

// These tools print the name and version followed by build or compatibility details.
fn verify_rust_tool(bin: &Path, label: &str, version: &str) -> Result<(), String> {
    let output = staged_version(bin, label, version)?;
    let mut fields = output.lines().next().unwrap_or_default().split_whitespace();
    if fields.next() != Some(label) || fields.next() != Some(version) {
        return Err(format!(
            "the {label} archive does not report version {version}"
        ));
    }
    Ok(())
}

/// Unpacks the `chrome-headless-shell` release `archive` without its top folder and proves it holds an executable
/// ELF `chrome-headless-shell` for `arch`. It does not run it: the node has none of the graphics and accessibility
/// libraries it loads, which only a development image installs. The fetch already matched the archive to its pinned
/// digest, which fixes the version.
fn chrome_headless_shell(
    root: &Path,
    version: &str,
    arch: LinuxArchitecture,
    archive: &Download,
) -> Result<bool, String> {
    const LABEL: &str = "chrome-headless-shell";
    let Some(dir) = version_dir(root, LABEL, LABEL, version)? else {
        return Ok(false);
    };
    let stage = Staged::new(&dir).map_err(io_error(LABEL, version, "stage"))?;
    let folder = match arch {
        LinuxArchitecture::X86_64 => "chrome-headless-shell-linux64",
        LinuxArchitecture::Aarch64 => "chrome-headless-shell-linux-arm64",
    };
    zip::extract_tree_under(archive.obtain()?, folder, stage.path(), MAX_CHROME_BYTES)
        .map_err(|e| format!("the chrome-headless-shell {version} archive does not unpack: {e}"))?;
    let binary = stage.path().join(LABEL);
    if !fs::symlink_metadata(&binary)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        || !elf_for(&binary, arch)
    {
        let arch_label = match arch {
            LinuxArchitecture::X86_64 => "x86-64",
            LinuxArchitecture::Aarch64 => "aarch64",
        };
        return Err(format!(
            "the chrome-headless-shell {version} archive has no executable {arch_label} chrome-headless-shell"
        ));
    }
    publish(stage, LABEL, version)
}

/// Whether `path` starts with the header of a little-endian 64-bit ELF file matching `arch`.
fn elf_for(path: &Path, arch: LinuxArchitecture) -> bool {
    let machine: u16 = match arch {
        LinuxArchitecture::X86_64 => 62,
        LinuxArchitecture::Aarch64 => 183,
    };
    let mut header = [0u8; 20];
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok_and(|()| {
            header[..4] == *b"\x7fELF"
                && header[4] == 2
                && header[5] == 1
                && header[18..20] == machine.to_le_bytes()
        })
}

/// Runs the executable regular file `<staged>/<label>` with `--version` in a scratch home on system folders only and
/// answers what it printed.
fn staged_version(staged: &Path, label: &str, version: &str) -> Result<String, String> {
    let binary = staged.join(label);
    if !fs::symlink_metadata(&binary)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    {
        return Err(format!(
            "the {label} {version} archive has no executable {label}"
        ));
    }
    let scratch = scratch_home().map_err(io_error(label, version, "scratch home"))?;
    let output = run_unpacked(|| {
        let mut command = BoundedCommand::new(&binary, CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", TOOL_PATH)
            .env("HOME", scratch.path())
            .current_dir(scratch.path())
            .discard_stderr();
        command
    })
    .map_err(|_| format!("{label} {version} does not run"))?;
    if !output.success() {
        return Err(format!("{label} {version} does not run"));
    }
    Ok(output.stdout_lossy())
}

fn scratch_home() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix("orbit-runtime-tool-")
        .tempdir()
}

/// A Vite+ home being built at its own path, removed when dropped unless it was marked whole.
struct Building {
    home: PathBuf,
    whole: bool,
}

impl Drop for Building {
    fn drop(&mut self) {
        if self.whole {
            return;
        }
        match fs::remove_dir_all(&self.home) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %self.home.display(), %error, "failed to remove an incomplete Vite+ home");
            }
        }
    }
}

/// How `vp` runs inside the home: the home and a scratch `HOME` and `TMPDIR`, so it writes nothing outside the home, no
/// update check, the system `PATH`, and the node's egress proxy, through which setup downloads its packages.
struct VpRun<'a> {
    home: &'a Path,
    scratch: &'a Path,
    proxy: Option<String>,
}

impl VpRun<'_> {
    fn command(&self, program: &Path, limit: Duration) -> BoundedCommand {
        let mut command = BoundedCommand::new(program, limit);
        command
            .env_clear()
            .env("PATH", TOOL_PATH)
            .env("HOME", self.scratch)
            .env("TMPDIR", self.scratch)
            .env("VP_HOME", self.home)
            .env("VP_NO_UPDATE_CHECK", "1")
            .env("CI", "1");
        if let Some(proxy) = &self.proxy {
            for name in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
                command.env(name, proxy);
            }
        }
        command
    }

    /// Runs `command`, failing with `what` and the redacted tail of its standard error.
    fn run(command: BoundedCommand, what: &str) -> Result<String, String> {
        let output = command.run().map_err(|e| format!("{what}: {e}"))?;
        if !output.success() {
            let tail = orbit_redact::redact_tail(&output.stderr_lossy(), 5);
            return Err(format!("{what} exited with {}: {tail}", output.status));
        }
        Ok(output.stdout_lossy())
    }

    /// The Node version the home runs: `<home>/bin/vp env exec node --version` in the home.
    fn node_version(&self) -> Result<String, String> {
        let mut command = self.command(&self.home.join("bin/vp"), CHECK_LIMIT);
        command
            .args(["env", "exec", "node", "--version"])
            .current_dir(self.home);
        Ok(Self::run(command, "the Vite+ home's node")?
            .trim_end()
            .to_owned())
    }
}

/// The `version` field of the package manifest at `path`.
fn package_version(path: &Path) -> Option<String> {
    package_field(path, "version")
}

/// Give vp setup private files it can rewrite without touching the published Node. Preserve
/// relative links as links and never use hard links or follow a directory symlink.
fn copy_node(source: &Path, dest: &Path) -> io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = dest.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&path)?;
            copy_node(&entry.path(), &path)?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(entry.path())?, path)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), path)?;
        } else {
            return Err(io::Error::other("unexpected file in Node release"));
        }
    }
    Ok(())
}

fn vite_home(
    root: &Path,
    id: &str,
    node_version: &str,
    node_archive: Option<(&Download, LinuxArchitecture)>,
    vp_version: &str,
    inspect: &Inspect,
) -> Result<bool, String> {
    plain_name("Vite+ home", id)?;
    plain_name("Node version", node_version)?;
    plain_name("vp version", vp_version)?;
    let home = root.join("vite-plus").join(id);
    if fs::symlink_metadata(home.join(COMPLETE)).is_ok_and(|meta| meta.is_file()) {
        return Ok(false);
    }
    let fail =
        |what: &'static str| move |error: io::Error| format!("Vite+ home {id}: {what}: {error}");
    let shared_node = root.join("node").join(node_version);
    let vp = root.join("vp").join(vp_version).join("vp");
    if !executable(&vp) || !executable(&shared_node.join("bin/node")) {
        return Err(format!(
            "Vite+ home {id}: vp {vp_version} and Node {node_version} must be installed first"
        ));
    }
    match fs::symlink_metadata(&home) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(fail("read")(error)),
        Ok(meta) => match super::vp_home_use(root, id, inspect) {
            // A home something serves or uses that lost `.complete` stays as it is: it gets its marker back only when
            // it proves whole without running vp, and is never removed or set up again here.
            Some(used) => {
                let pins = HomePins {
                    root,
                    home: &home,
                    node_version,
                    vp_version,
                };
                pins.check().map_err(|why| {
                    format!(
                        "Vite+ home {id} lacks {COMPLETE} and is in use ({used}), but it is not whole, so it is left \
                         as it is: {why}"
                    )
                })?;
                restore_complete(&home).map_err(fail("mark complete"))?;
                return Ok(true);
            }
            // Nothing uses it: a failed or interrupted build, started over.
            None if meta.is_dir() => fs::remove_dir_all(&home).map_err(fail("remove"))?,
            None => fs::remove_file(&home).map_err(fail("remove"))?,
        },
    }
    fs::create_dir_all(root.join("vite-plus")).map_err(fail("create"))?;
    fs::create_dir(&home).map_err(fail("create"))?;
    let mut building = Building {
        home: home.clone(),
        whole: false,
    };
    let scratch = scratch_home().map_err(fail("scratch home"))?;
    let run = VpRun {
        home: &home,
        scratch: scratch.path(),
        proxy: orbit_host::egress_proxy(),
    };

    // vp's setup takes the pinned Node from the home's bundled runtimes rather than downloading one.
    let bundled = home.join("js_runtime/node").join(node_version);
    fs::create_dir_all(&bundled).map_err(fail("create"))?;
    if let Some((archive, arch)) = node_archive {
        unpack_node(archive.obtain()?, node_version, arch, &bundled)?;
    } else {
        copy_node(&shared_node, &bundled).map_err(fail("copy Node"))?;
    }
    let mut setup = run.command(&vp, SETUP_LIMIT);
    setup
        .env("VP_SETUP_NODE_VERSION", node_version)
        .env("VP_SELF_SETUP_NO_MODIFY_PATH", "1")
        .env("VP_SELF_SETUP_SHELL", "sh")
        .current_dir(scratch.path())
        .discard_stdout();
    VpRun::run(setup, "vp setup")?;
    let mut default = run.command(&home.join("bin/vp"), CHECK_LIMIT);
    default
        .args(["env", "default", node_version])
        .current_dir(scratch.path())
        .discard_stdout();
    VpRun::run(default, "vp env default")?;

    let expected = format!("v{node_version}");
    let got = run.node_version()?;
    if got != expected {
        return Err(format!("the Vite+ home runs Node {got}, not {expected}"));
    }
    let package = home
        .join(vp_version)
        .join("node_modules/vite-plus/package.json");
    let runtimes: Vec<OsString> = fs::read_dir(home.join("js_runtime/node"))
        .map_err(fail("read"))?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<_>>()
        .map_err(fail("read"))?;
    if package_version(&package).as_deref() != Some(vp_version)
        || runtimes != [OsString::from(node_version)]
    {
        return Err(format!(
            "the Vite+ home is not vite-plus {vp_version} on Node {node_version} alone"
        ));
    }

    // One unpacked Node: the home's bundled Node links to the shared one when setup left it as unpacked.
    if same_tree(&bundled, &shared_node).map_err(fail("compare"))? {
        fs::remove_dir_all(&bundled).map_err(fail("link the shared Node"))?;
        std::os::unix::fs::symlink(format!("../../../../node/{node_version}"), &bundled)
            .map_err(fail("link the shared Node"))?;
        let got = run.node_version()?;
        if got != expected {
            return Err(format!(
                "the Vite+ home runs Node {got} through the shared Node"
            ));
        }
    }
    drop(scratch);

    stage::seal_writable(&home).map_err(fail("set ownership and modes"))?;
    let complete = home.join(COMPLETE);
    fs::write(&complete, b"").map_err(fail("mark complete"))?;
    fs::set_permissions(&complete, fs::Permissions::from_mode(0o644))
        .map_err(fail("mark complete"))?;
    if as_root() {
        std::os::unix::fs::lchown(&complete, Some(0), Some(0)).map_err(fail("mark complete"))?;
    }
    building.whole = true;
    Ok(true)
}

/// Writes `.complete` (mode 0644, root's when the agent runs as root) under a temporary name and renames it into place.
fn restore_complete(home: &Path) -> io::Result<()> {
    let temporary = home.join(format!("{COMPLETE}.{}.tmp", std::process::id()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&temporary)?;
    let result = (|| {
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        if as_root() {
            std::os::unix::fs::lchown(&temporary, Some(0), Some(0))?;
        }
        file.sync_all()?;
        fs::rename(&temporary, home.join(COMPLETE))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// What a whole Vite+ home holds for its pins, checked by reading it and running its bundled Node's `--version`
/// alone: never `vp`, which writes into the home.
struct HomePins<'a> {
    root: &'a Path,
    home: &'a Path,
    node_version: &'a str,
    vp_version: &'a str,
}

impl HomePins<'_> {
    fn check(&self) -> Result<(), String> {
        let Self {
            root,
            home,
            node_version,
            vp_version,
        } = *self;
        if !fs::symlink_metadata(home).is_ok_and(|meta| meta.is_dir()) {
            return Err("it is no folder".into());
        }
        if fs::read_link(home.join("current")).ok().as_deref() != Some(Path::new(vp_version)) {
            return Err(format!("current does not name {vp_version}"));
        }
        let package = home
            .join(vp_version)
            .join("node_modules/vite-plus/package.json");
        if package_version(&package).as_deref() != Some(vp_version) {
            return Err(format!("it does not hold vite-plus {vp_version}"));
        }
        // vp's setup installs the pinned vp binary itself into the release folder.
        let installed = home.join(vp_version).join("bin/vp");
        let pinned = root.join("vp").join(vp_version).join("vp");
        let same_vp = fs::symlink_metadata(&installed)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
            && same_tree(&installed, &pinned).unwrap_or(false);
        if !same_vp {
            return Err(format!(
                "{vp_version}/bin/vp is not the pinned vp {vp_version}"
            ));
        }
        self.check_helpers(&installed)?;
        let config = home.join("config.json");
        let default = package_field(&config, "defaultNodeVersion");
        if default.as_deref() != Some(node_version) {
            return Err(format!("its default Node is not {node_version}"));
        }
        self.check_runtime()?;
        check_sealed(home)
    }

    /// `bin/vp` and every other helper in `bin` resolve inside the home to the installed vp.
    fn check_helpers(&self, installed: &Path) -> Result<(), String> {
        let home = self.home;
        let bin = home.join("bin");
        let canonical_vp = fs::canonicalize(installed).map_err(|e| format!("{e}"))?;
        let entries = fs::read_dir(&bin).map_err(|e| format!("cannot read bin: {e}"))?;
        let mut has_vp = false;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read bin: {e}"))?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| format!("{e}"))?;
            if !meta.file_type().is_symlink() {
                continue;
            }
            let name = entry.file_name();
            if fs::canonicalize(&path).ok().as_deref() != Some(canonical_vp.as_path()) {
                return Err(format!(
                    "bin/{} does not lead to the installed vp",
                    name.to_string_lossy()
                ));
            }
            has_vp |= name == "vp";
        }
        if !has_vp {
            return Err("it has no bin/vp".into());
        }
        Ok(())
    }

    /// The pinned Node is the home's one runtime: a link to the shared Node or an unpacked copy, which runs as that
    /// version.
    fn check_runtime(&self) -> Result<(), String> {
        let (home, node_version) = (self.home, self.node_version);
        let only = |dir: &Path, name: &str| {
            fs::read_dir(dir).is_ok_and(|entries| {
                let names: Vec<OsString> = entries
                    .filter_map(|e| e.ok().map(|e| e.file_name()))
                    .collect();
                names == [OsString::from(name)]
            })
        };
        if !only(&home.join("js_runtime"), "node")
            || !only(&home.join("js_runtime/node"), node_version)
        {
            return Err(format!("its runtimes are not Node {node_version} alone"));
        }
        let runtime = home.join("js_runtime/node").join(node_version);
        let meta = fs::symlink_metadata(&runtime).map_err(|e| format!("{e}"))?;
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&runtime).map_err(|e| format!("{e}"))?;
            if target != Path::new(&format!("../../../../node/{node_version}")) {
                return Err(format!("its Node links to {}", target.display()));
            }
        } else if !meta.is_dir() {
            return Err("its Node is no folder".into());
        }
        let node = runtime.join("bin/node");
        if !executable(&node) {
            return Err(format!("its Node {node_version} has no executable node"));
        }
        let got = run_node(&node, node_version)?;
        if got != format!("v{node_version}") {
            return Err(format!("its Node runs as {got}"));
        }
        Ok(())
    }
}

/// The string field `field` of the JSON object at `path`.
fn package_field(path: &Path, field: &str) -> Option<String> {
    let mut text = String::new();
    fs::File::open(path)
        .ok()?
        .take(1024 * 1024)
        .read_to_string(&mut text)
        .ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value.get(field)?.as_str().map(str::to_owned)
}

/// Every entry under `home` is readable by all and writable by its owner alone, and root's when the agent runs as
/// root, as [`stage::seal_writable`] leaves it. Never follows a link.
fn check_sealed(home: &Path) -> Result<(), String> {
    let as_root = as_root();
    let mut pending = vec![home.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if as_root && (meta.uid() != 0 || meta.gid() != 0) {
            return Err(format!("{} is not root's", path.display()));
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode();
        if mode & 0o022 != 0 || mode & 0o444 != 0o444 {
            return Err(format!("{} has mode {:o}", path.display(), mode & 0o7777));
        }
        if meta.is_dir() {
            for entry in fs::read_dir(&path).map_err(|e| format!("{}: {e}", path.display()))? {
                pending.push(
                    entry
                        .map_err(|e| format!("{}: {e}", path.display()))?
                        .path(),
                );
            }
        }
    }
    Ok(())
}

fn as_root() -> bool {
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Whether the trees at `a` and `b` hold the same names, kinds, file contents and link targets. Never follows a link.
fn same_tree(a: &Path, b: &Path) -> io::Result<bool> {
    let mut pending = vec![(a.to_path_buf(), b.to_path_buf())];
    while let Some((a, b)) = pending.pop() {
        let (meta_a, meta_b) = (fs::symlink_metadata(&a)?, fs::symlink_metadata(&b)?);
        let (kind_a, kind_b) = (meta_a.file_type(), meta_b.file_type());
        if kind_a.is_symlink() || kind_b.is_symlink() {
            if !(kind_a.is_symlink() && kind_b.is_symlink())
                || fs::read_link(&a)? != fs::read_link(&b)?
            {
                return Ok(false);
            }
        } else if kind_a.is_dir() || kind_b.is_dir() {
            if !(kind_a.is_dir() && kind_b.is_dir()) {
                return Ok(false);
            }
            let names = |dir: &Path| -> io::Result<Vec<OsString>> {
                let mut names = fs::read_dir(dir)?
                    .map(|entry| entry.map(|e| e.file_name()))
                    .collect::<io::Result<Vec<_>>>()?;
                names.sort();
                Ok(names)
            };
            let (names_a, names_b) = (names(&a)?, names(&b)?);
            if names_a != names_b {
                return Ok(false);
            }
            pending.extend(names_a.iter().map(|name| (a.join(name), b.join(name))));
        } else if !(kind_a.is_file() && kind_b.is_file())
            || meta_a.len() != meta_b.len()
            || !same_content(&a, &b)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut file_a, mut file_b) = (fs::File::open(a)?, fs::File::open(b)?);
    let (mut buf_a, mut buf_b) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    loop {
        let read = file_a.read(&mut buf_a)?;
        if read == 0 {
            return Ok(file_b.read(&mut buf_b[..1])? == 0);
        }
        file_b.read_exact(&mut buf_b[..read])?;
        if buf_a[..read] != buf_b[..read] {
            return Ok(false);
        }
    }
}
