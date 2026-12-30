//! Portable, verified provider CLI releases under a shared runtime root.
//! The caller serializes publication and supplies the artifact for a pin of the Hub's approved set
//! ([`orbit_proto::provider_cli`]), which the Agent keeps in its state folder ([`load_approved`]).

use orbit_proto::provider_cli::{ApprovedSet, Artifact, HostUse, Report};
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Symlinks};
use orbit_command::BoundedCommand;

use crate::stage::{self, Existing, Staged};

/// How long a version check may run.
const VERSION_CHECK_LIMIT: Duration = Duration::from_secs(120);
/// The `PATH` a version check runs with: system folders only, never the runtime's own.
const CHECK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// One agent CLI the runtime folder serves to every Instance's Conn Server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentCli {
    Claude,
    Codex,
    Agy,
    Grok,
}

impl AgentCli {
    /// Every CLI, in the order of [`orbit_proto::provider_cli::CLIS`].
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Agy, Self::Grok];

    /// The tool folder under the runtime root, and the name steps describe it by.
    pub fn folder(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Grok => "grok",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Agy => "Antigravity",
            Self::Grok => "Grok",
        }
    }
}

/// Platforms the Hub's approved set carries downloads for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    LinuxX64,
    LinuxArm64,
    DarwinArm64,
}

impl Target {
    pub fn native() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(Self::LinuxX64),
            ("linux", "aarch64") => Some(Self::LinuxArm64),
            ("macos", "aarch64") => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    /// Whether this target is a Linux node (`x86_64` or `aarch64`).
    #[must_use]
    pub const fn is_linux(self) -> bool {
        matches!(self, Self::LinuxX64 | Self::LinuxArm64)
    }

    /// The provider CLI target matching a Linux node architecture.
    #[must_use]
    pub const fn from_linux_arch(arch: orbit_proto::role_settings::LinuxArchitecture) -> Self {
        match arch {
            orbit_proto::role_settings::LinuxArchitecture::X86_64 => Self::LinuxX64,
            orbit_proto::role_settings::LinuxArchitecture::Aarch64 => Self::LinuxArm64,
        }
    }

    /// This platform's release of each CLI in the Hub's approved `set`, failing cleanly if a
    /// legacy persisted set lacks `linux_arm64` artifacts for a Linux ARM64 node.
    pub fn try_pins(self, set: &ApprovedSet) -> Result<[Pin; 4], String> {
        let mut out = Vec::with_capacity(AgentCli::ALL.len());
        for cli in AgentCli::ALL {
            let release = set
                .release(cli.folder())
                .expect("an approved set holds every known CLI");
            let artifact = match self {
                Self::LinuxX64 => release.linux_x64.clone(),
                Self::LinuxArm64 => release.linux_arm64.clone().ok_or_else(|| {
                    format!(
                        "{}: approved set has no linux-aarch64 artifact",
                        cli.folder()
                    )
                })?,
                Self::DarwinArm64 => release.darwin_arm64.clone(),
            };
            out.push(Pin {
                cli,
                version: release.version.clone(),
                artifact,
            });
        }
        Ok(out
            .try_into()
            .expect("AgentCli::ALL has four provider CLIs"))
    }

    /// This platform's release of each CLI in the Hub's approved `set`. Never the recipe this Agent was built with.
    pub fn pins(self, set: &ApprovedSet) -> [Pin; 4] {
        self.try_pins(set)
            .expect("approved set holds artifacts for this platform")
    }
}

/// One CLI release to install on this platform: the approved version, its download and the download's SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub cli: AgentCli,
    pub version: String,
    pub artifact: Artifact,
}

impl AgentCli {
    pub fn driver(self) -> &'static str {
        match self {
            Self::Claude => "claudeAgent",
            Self::Codex => "codex",
            Self::Agy => "antigravity",
            Self::Grok => "grok",
        }
    }

    pub fn entry(self) -> &'static str {
        if self == Self::Codex {
            "bin/codex"
        } else {
            self.folder()
        }
    }

    pub fn bin_target(self) -> String {
        format!("../{}/current/{}", self.folder(), self.entry())
    }
}

// A proof binds the verified archive to every entry of the sealed tree. A chmod,
// replacement or in-place write changes ctime even if mtime and size are restored.
// The observer can check this without reading gigabytes or executing host files.
// Btrfs can assign a new device number to a cloned or remounted subvolume.
// Require every entry to share the root's device without hashing that number.
fn stamp(dir: &Path, digest: &str) -> io::Result<String> {
    let root_dev = fs::symlink_metadata(dir)?.dev();
    stamp_with_device(dir, digest, root_dev, |m| m.dev())
}

fn stamp_with_device(
    dir: &Path,
    digest: &str,
    root_dev: u64,
    device: impl Fn(&fs::Metadata) -> u64,
) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(path) = todo.pop() {
        let m = fs::symlink_metadata(&path)?;
        if device(&m) != root_dev || (path == dir && !m.is_dir()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        hash.update(
            path.strip_prefix(dir)
                .map_err(io::Error::other)?
                .as_os_str()
                .as_encoded_bytes(),
        );
        // Publishing changes only the top directory's ctime.
        for n in [
            m.ino(),
            m.mode() as u64,
            m.uid() as u64,
            m.gid() as u64,
            m.size(),
        ] {
            hash.update(n.to_le_bytes());
        }
        if path != dir {
            hash.update(m.ctime().to_le_bytes());
            hash.update(m.ctime_nsec().to_le_bytes());
        }
        if m.is_dir() {
            let mut children = fs::read_dir(path)?
                .map(|e| e.map(|e| e.path()))
                .collect::<io::Result<Vec<_>>>()?;
            children.sort();
            todo.extend(children);
        }
    }
    Ok(format!("{digest} {:x}", hash.finalize()))
}

fn proof(dir: &Path, version: &str) -> std::path::PathBuf {
    dir.with_file_name(format!(".{version}.verified"))
}

pub fn installed(root: &Path, cli: AgentCli, version: &str, digest: &str) -> bool {
    let parent = root.join(cli.folder());
    let dir = parent.join(version);
    fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir())
        && fs::read_to_string(proof(&dir, version))
            .is_ok_and(|expected| stamp(&dir, digest).is_ok_and(|actual| actual == expected))
}

/// The version `cli`'s active executable belongs to: `<root>/bin/<cli>` names `current`, `current` names one release
/// folder, and that release holds the executable. `None` when any link is missing or foreign.
pub fn active(root: &Path, cli: AgentCli) -> Option<String> {
    let name = cli.folder();
    if fs::read_link(root.join("bin").join(name)).ok()? != Path::new(&cli.bin_target()) {
        return None;
    }
    let version = fs::read_link(root.join(name).join("current"))
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    let entry = root.join(name).join(&version).join(cli.entry());
    (stage::plain_name(&version)
        && fs::symlink_metadata(entry).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0))
    .then_some(version)
}

/// Each CLI the root exposes, by Conn driver, with its active version ([`active`]).
pub fn active_drivers(root: &Path) -> Vec<crate::conn_guest::Driver> {
    AgentCli::ALL
        .into_iter()
        .filter_map(|cli| active(root, cli).map(|version| (cli.driver(), version)))
        .collect()
}

/// Where the Agent keeps the Hub's approved set. Only a Hub order writes it.
fn approved_path(state: &Path) -> PathBuf {
    state.join("provider-clis.json")
}

/// The digest of the set whose activation failed, and the failure's code.
fn failed_path(state: &Path) -> PathBuf {
    state.join("provider-clis.failed")
}

/// The approved set the Hub last sent this machine. `None` until a Hub sends one: the machine then keeps the CLIs it
/// has and installs none.
pub fn load_approved(state: &Path) -> Option<ApprovedSet> {
    let bytes = fs::read(approved_path(state)).ok()?;
    serde_json::from_slice::<ApprovedSet>(&bytes)
        .ok()
        .filter(|set| set.validate().is_ok())
}

/// Keeps `set` as the approved set, so a restart, an Agent update and every later state tick activate the same
/// versions. Refuses a set that fails [`ApprovedSet::validate`].
pub fn save_approved(state: &Path, set: &ApprovedSet) -> Result<(), String> {
    set.validate()?;
    let bytes = serde_json::to_vec(set).map_err(|e| format!("encode the provider CLIs: {e}"))?;
    orbit_atomic_file::publish_file_if_changed(&approved_path(state), &bytes, 0o600)
        .map(|_| ())
        .map_err(|e| format!("save the provider CLIs: {e}"))
}

/// This platform's pins of the approved set, if the Hub sent one with artifacts for this platform.
pub fn approved_pins(state: &Path) -> Option<[Pin; 4]> {
    let target = Target::native()?;
    load_approved(state).and_then(|set| target.try_pins(&set).ok())
}

/// Records the outcome of activating the held set: `failed` names the error code, `None` clears an earlier failure.
/// A failure stays reported until the same set activates or the Hub sends another one.
pub fn record_outcome(state: &Path, failed: Option<&str>) -> Result<(), String> {
    let path = failed_path(state);
    match (failed, load_approved(state)) {
        (Some(code), Some(set)) => {
            orbit_atomic_file::publish_file_if_changed(
                &path,
                format!("{} {code}\n", set.digest()).as_bytes(),
                0o600,
            )
            .map_err(|e| format!("record the provider CLI outcome: {e}"))?;
        }
        _ => match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("record the provider CLI outcome: {e}")),
        },
    }
    Ok(())
}

/// What this machine reports about its provider CLIs: the held set, each CLI's active version, the last failure to
/// activate the held set and whether its own Conn Server (`host`) uses them. While that is pending the managed links do
/// not prove that the held set runs, so no version is claimed. Without a held set there is nothing to prove, and the Hub
/// reads what an earlier build installed.
pub fn report(state: &Path, root: &Path, host: Option<HostUse>) -> Report {
    let held = load_approved(state);
    let approved = held.as_ref().map(ApprovedSet::digest);
    let failed = fs::read_to_string(failed_path(state))
        .ok()
        .and_then(|text| {
            let (digest, code) = text.trim_end().split_once(' ')?;
            (Some(digest) == approved.as_deref()
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
            .then(|| code.to_owned())
        });
    let active = AgentCli::ALL
        .into_iter()
        .filter(|_| approved.is_none() || host != Some(HostUse::Pending))
        .filter_map(|cli| self::active(root, cli).map(|v| (cli.folder().to_owned(), v)))
        .collect();
    Report {
        approved,
        held: held.map(Box::new),
        active,
        failed,
        host,
    }
}

fn executable(root: &Path, rel: &str, target: Target) -> Result<(), String> {
    let path = root.join(rel);
    let mut header = [0; 64];
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
        || !path
            .canonicalize()
            .is_ok_and(|p| root.canonicalize().is_ok_and(|r| p == r.join(rel)))
    {
        return Err(format!("package has no {rel} executable"));
    }
    let valid = fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .is_ok()
        && match target {
            Target::LinuxX64 => {
                header.starts_with(b"\x7fELF\x02\x01\x01")
                    && matches!(header[16..18], [2 | 3, 0])
                    && header[18..20] == [62, 0]
            }
            Target::LinuxArm64 => {
                header.starts_with(b"\x7fELF\x02\x01\x01")
                    && matches!(header[16..18], [2 | 3, 0])
                    && header[18..20] == [183, 0]
            }
            Target::DarwinArm64 => {
                header.starts_with(&[0xcf, 0xfa, 0xed, 0xfe, 12, 0, 0, 1])
                    && header[12..16] == [2, 0, 0, 0]
            }
        };
    if !valid {
        return Err(format!("wrong native target for {rel}"));
    }
    Ok(())
}

fn manifest(path: &Path, expected: serde_json::Value) -> Result<(), String> {
    let actual = fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    if !actual.is_some_and(|doc| {
        expected
            .as_object()
            .is_some_and(|fields| fields.iter().all(|(k, v)| doc.get(k) == Some(v)))
    }) {
        return Err("invalid provider package manifest or target".into());
    }
    Ok(())
}

/// Verify and publish a complete native release. A failed check leaves the installed tree untouched.
pub fn install(
    cli: AgentCli,
    root: &Path,
    version: &str,
    digest: &str,
    archive: &Path,
) -> Result<bool, String> {
    use serde_json::json;
    let target = Target::native().ok_or("unsupported provider CLI platform")?;
    if !stage::plain_name(version) {
        return Err("invalid CLI version".into());
    }
    if installed(root, cli, version, digest) {
        return Ok(false);
    }
    let parent = root.join(cli.folder());
    if fs::symlink_metadata(&parent).is_ok_and(|m| !m.is_dir()) {
        return Err("unsafe provider directory".into());
    }
    if !fs::symlink_metadata(archive).is_ok_and(|m| m.is_file()) {
        return Err("download is not a regular file".into());
    }
    if !orbit_agent_tools::agent_install::runtime::sha256_file(archive)
        .is_ok_and(|got| got == digest)
    {
        return Err("provider artifact checksum mismatch".into());
    }
    let dir = parent.join(version);
    let io = |e: io::Error| format!("{} {version} publish: {e}", cli.folder());
    let stage = Staged::new(&dir).map_err(io)?;
    let dest = stage.path();
    let binary = dest.join(cli.entry());
    let unpack = |path: &Path, links| {
        tarball::unpack_tree(archive, path, links)
            .map_err(|e| format!("provider archive does not unpack: {e}"))
    };
    match cli {
        AgentCli::Claude | AgentCli::Agy => {
            let scratch = dest.join(".unpack");
            fs::create_dir(&scratch).map_err(io)?;
            unpack(&scratch, Symlinks::Reject)?;
            let rel = if cli == AgentCli::Claude {
                "package/claude"
            } else {
                "antigravity"
            };
            executable(&scratch, rel, target)?;
            if cli == AgentCli::Claude {
                let (os, cpu) = match target {
                    Target::LinuxX64 => ("linux", "x64"),
                    Target::LinuxArm64 => ("linux", "arm64"),
                    Target::DarwinArm64 => ("darwin", "arm64"),
                };
                manifest(
                    &scratch.join("package/package.json"),
                    json!({"name":format!("@anthropic-ai/claude-code-{os}-{cpu}"),"version":version,"os":[os],"cpu":[cpu]}),
                )?;
            }
            fs::rename(scratch.join(rel), &binary).map_err(io)?;
            fs::remove_dir_all(scratch).map_err(io)?;
        }
        AgentCli::Codex => {
            unpack(dest, Symlinks::AllowInRoot)?;
            for rel in [
                "bin/codex-code-mode-host",
                "bin/codex-exec-server",
                "codex-path/rg",
                "codex-resources/voice/bin/codex-voice-host",
            ] {
                executable(dest, rel, target)?;
            }
            if target.is_linux() {
                executable(dest, "codex-resources/bwrap", target)?;
            }
            let triple = match target {
                Target::LinuxX64 => "x86_64-unknown-linux-musl",
                Target::LinuxArm64 => "aarch64-unknown-linux-musl",
                Target::DarwinArm64 => "aarch64-apple-darwin",
            };
            manifest(
                &dest.join("codex-package.json"),
                json!({"version":version,"target":triple,"entrypoint":cli.entry(),"execServer":"bin/codex-exec-server","pathDir":"codex-path","resourcesDir":"codex-resources"}),
            )?;
            manifest(
                &dest.join("codex-resources/voice/manifest.json"),
                json!({"appVersion":version,"appTarget":triple}),
            )?;
        }
        AgentCli::Grok => {
            fs::copy(archive, &binary).map_err(io)?;
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).map_err(io)?;
        }
    }
    executable(dest, cli.entry(), target)?;
    stage::seal(dest).map_err(io)?;
    prove_version(cli, dest, version)?;
    let verified = stamp(dest, digest).map_err(io)?;
    // Record the staged inode first. If interrupted before the rename, the
    // old tree remains usable and cannot match this proof on the next pass.
    orbit_atomic_file::publish_file(&proof(&dir, version), verified.as_bytes(), 0o644)
        .map_err(io)?;
    stage.publish(Existing::Replace).map_err(io)?;
    Ok(true)
}

/// Runs the staged executable's `--version` with a scratch home and configuration folder, so the check writes nothing
/// into the release or any user's home, and compares what it prints with the pinned version.
fn prove_version(cli: AgentCli, staged: &Path, version: &str) -> Result<(), String> {
    check_version(cli, &staged.join(cli.entry()), version)
}

/// Run the activated bin link, including on a fresh boot with no publication.
pub fn verify_active(root: &Path, pin: &Pin) -> Result<(), String> {
    check_version(
        pin.cli,
        &root.join("bin").join(pin.cli.folder()),
        &pin.version,
    )
}

fn check_version(cli: AgentCli, program: &Path, version: &str) -> Result<(), String> {
    let label = cli.label();
    let scratch = tempfile::Builder::new()
        .prefix("orbit-agent-cli-check-")
        .tempdir()
        .map_err(|e| format!("{label} {version}: scratch home: {e}"))?;
    let home = scratch.path();
    let output = stage::run_unpacked(|| {
        let mut command = BoundedCommand::new(program, VERSION_CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", CHECK_PATH)
            .env("HOME", home)
            .current_dir(home)
            .discard_stderr();
        match cli {
            AgentCli::Claude => {
                command
                    .env("CLAUDE_CONFIG_DIR", home)
                    .env("DISABLE_AUTOUPDATER", "1");
            }
            AgentCli::Codex => {
                command.env("CODEX_HOME", home);
            }
            AgentCli::Agy => {
                command
                    .env("GEMINI_HOME", home)
                    .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
            }
            AgentCli::Grok => {
                command
                    .env("GROK_HOME", home)
                    .env("GROK_DISABLE_AUTOUPDATER", "1");
            }
        }
        command
    })
    .map_err(|_| format!("{label} {version} does not run"))?;
    if !output.success() {
        return Err(format!("{label} {version} does not run"));
    }
    let stdout = output.stdout_lossy();
    let got = stdout.trim_end_matches('\n');
    let matches = match cli {
        AgentCli::Claude => got == format!("{version} (Claude Code)"),
        AgentCli::Codex => got == format!("codex-cli {version}"),
        AgentCli::Agy => got == version,
        AgentCli::Grok => got
            .strip_prefix(&format!("grok {version}"))
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' ')),
    };
    if !matches {
        return Err(format!(
            "the {label} {version} archive reports a different version"
        ));
    }
    Ok(())
}

/// Replace one managed symlink by rename. Retain the last working sibling
/// before switching current, including across an interrupted activation.
pub fn switch(path: &Path, target: &str, cli: AgentCli) -> Result<bool, String> {
    use std::os::unix::fs::symlink;
    let io = |e: io::Error| format!("provider link: {e}");
    let parent = path.parent().ok_or("missing link parent")?;
    fs::create_dir_all(parent).map_err(io)?;
    if !fs::symlink_metadata(parent).map_err(io)?.is_dir() {
        return Err("invalid provider link parent".into());
    }
    let publish = |link: &Path, to: &str| {
        if fs::symlink_metadata(link).is_ok_and(|m| !m.is_symlink()) {
            return Err("unmanaged provider link".to_owned());
        }
        let scratch = tempfile::tempdir_in(parent).map_err(io)?;
        let tmp = scratch.path().join("link");
        symlink(to, &tmp).map_err(io)?;
        fs::rename(tmp, link).map_err(io)
    };
    if let Ok(old) = fs::read_link(path) {
        if old == Path::new(target) {
            return Ok(false);
        }
        if path.ends_with("current")
            && let Some(old) = old.to_str()
            && stage::plain_name(old)
        {
            let dir = parent.join(old);
            let valid = fs::read_to_string(proof(&dir, old)).ok().and_then(|v| {
                v.split_once(' ')
                    .map(|(sha, _)| stamp(&dir, sha).is_ok_and(|s| s == v))
            });
            if valid.unwrap_or_else(|| {
                fs::symlink_metadata(dir.join(cli.entry()))
                    .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
            }) {
                publish(&parent.join("previous"), old)?;
            }
        }
    }
    publish(path, target)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approved(claude: &str) -> ApprovedSet {
        let mut set = ApprovedSet::core();
        set.claude.version = claude.into();
        set
    }

    #[test]
    fn pins_come_from_the_approved_set_for_each_platform() {
        let set = approved("9.9.9");
        let [claude, _, _, grok] = Target::LinuxX64.pins(&set);
        assert_eq!(
            (claude.cli, claude.version.as_str()),
            (AgentCli::Claude, "9.9.9")
        );
        assert_eq!(claude.artifact, set.claude.linux_x64);
        assert_eq!(grok.artifact, set.grok.linux_x64);
        let [claude_arm64, _, _, grok_arm64] = Target::LinuxArm64.pins(&set);
        assert_eq!(
            claude_arm64.artifact,
            *set.claude.linux_arm64.as_ref().unwrap()
        );
        assert_eq!(grok_arm64.artifact, *set.grok.linux_arm64.as_ref().unwrap());
        assert_eq!(
            Target::DarwinArm64.pins(&set)[3].artifact,
            set.grok.darwin_arm64
        );

        let mut legacy = set.clone();
        legacy.claude.linux_arm64 = None;
        assert!(Target::LinuxArm64.try_pins(&legacy).is_err());
    }

    #[test]
    fn executable_validates_linux_arm64_elf_and_rejects_cross_arch() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, machine: u16| {
            let mut header = [0u8; 64];
            header[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
            header[16..18].copy_from_slice(&3u16.to_le_bytes());
            header[18..20].copy_from_slice(&machine.to_le_bytes());
            let path = dir.path().join(name);
            fs::write(&path, header).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        make("x64", 62);
        make("arm64", 183);
        executable(dir.path(), "x64", Target::LinuxX64).unwrap();
        executable(dir.path(), "arm64", Target::LinuxArm64).unwrap();
        assert!(executable(dir.path(), "x64", Target::LinuxArm64).is_err());
        assert!(executable(dir.path(), "arm64", Target::LinuxX64).is_err());
    }

    #[test]
    fn the_report_names_the_active_release_and_a_failure_only_for_the_held_set() {
        use std::os::unix::fs::symlink;
        let state = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let (state, root) = (state.path(), root.path());
        // Nothing held and nothing active: an Agent that has not heard from a Hub.
        assert_eq!(report(state, root, None), Report::default());
        assert!(load_approved(state).is_none());

        for version in ["1.0.0", "1.1.0"] {
            let release = root.join("grok").join(version);
            fs::create_dir_all(&release).unwrap();
            fs::write(release.join("grok"), b"#!/bin/sh\n").unwrap();
            fs::set_permissions(release.join("grok"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::create_dir_all(root.join("bin")).unwrap();
        symlink(AgentCli::Grok.bin_target(), root.join("bin/grok")).unwrap();
        symlink("1.0.0", root.join("grok/current")).unwrap();
        // A link to another program is not an active release.
        symlink("/usr/bin/env", root.join("bin/codex")).unwrap();
        // Without a held set even a busy Conn Server hides nothing: the Hub reads what an earlier build installed.
        for host in [None, Some(HostUse::Managed), Some(HostUse::Pending)] {
            assert_eq!(
                report(state, root, host).active,
                [("grok".to_owned(), "1.0.0".to_owned())].into()
            );
        }
        assert_eq!(active_drivers(root), [("grok", "1.0.0".to_owned())]);

        let first = approved("9.9.9");
        save_approved(state, &first).unwrap();
        assert!(
            report(state, root, Some(HostUse::Pending))
                .active
                .is_empty()
        );
        assert_eq!(load_approved(state), Some(first.clone()));
        record_outcome(state, Some(orbit_proto::provider_cli::INSTALL_FAILED)).unwrap();
        let failed = report(state, root, None);
        assert_eq!(failed.approved, Some(first.digest()));
        assert_eq!(
            failed.failed.as_deref(),
            Some("conn.provider_install_failed")
        );
        assert_eq!(
            failed.rollout(&first),
            orbit_proto::provider_cli::Rollout::Failed
        );

        // Another approved set: the earlier failure says nothing about it.
        let second = approved("9.9.8");
        save_approved(state, &second).unwrap();
        assert_eq!(report(state, root, None).failed, None);
        record_outcome(state, Some(orbit_proto::provider_cli::INSTALL_FAILED)).unwrap();
        record_outcome(state, None).unwrap();
        assert_eq!(report(state, root, None).failed, None);

        // A set naming a foreign download is refused and never replaces the held one.
        let mut foreign = approved("9.9.7");
        foreign.codex.darwin_arm64.url = "https://downloads.example/codex.tar.gz".into();
        assert!(save_approved(state, &foreign).is_err());
        assert_eq!(load_approved(state), Some(second));
    }

    #[test]
    fn stamp_survives_a_device_change_for_the_whole_tree() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cli"), b"binary").unwrap();
        let on_device = |dev| stamp_with_device(dir.path(), "digest", dev, |_| dev).unwrap();
        assert_eq!(on_device(1), on_device(2));
    }

    #[test]
    fn stamp_rejects_an_entry_on_another_device() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("cli"), b"binary").unwrap();
        let err = stamp_with_device(dir.path(), "digest", 1, |m| if m.is_dir() { 1 } else { 2 })
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
