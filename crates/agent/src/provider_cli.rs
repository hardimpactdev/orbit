//! Portable, verified provider CLI releases under a shared runtime root.
//! The caller serializes publication and supplies the artifact for the generated target pin.

use crate::pins;
use sha2::{Digest as _, Sha256};
use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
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

/// Platforms with verified archives in Core YAML.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    LinuxX64,
    DarwinArm64,
}

impl Target {
    pub fn native() -> Option<Self> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => Some(Self::LinuxX64),
            ("macos", "aarch64") => Some(Self::DarwinArm64),
            _ => None,
        }
    }

    pub fn pins(self) -> [Pin; 4] {
        use pins::*;
        let select = |linux, darwin| match self {
            Self::LinuxX64 => linux,
            Self::DarwinArm64 => darwin,
        };
        [
            (
                AgentCli::Claude,
                CLAUDE_CODE_VERSION,
                select(CLAUDE_CODE, CLAUDE_CODE_DARWIN_ARM64),
            ),
            (
                AgentCli::Codex,
                CODEX_VERSION,
                select(CODEX, CODEX_DARWIN_ARM64),
            ),
            (AgentCli::Agy, AGY_VERSION, select(AGY, AGY_DARWIN_ARM64)),
            (
                AgentCli::Grok,
                GROK_VERSION,
                select(GROK, GROK_DARWIN_ARM64),
            ),
        ]
        .map(|(cli, version, artifact)| Pin {
            cli,
            version,
            artifact,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pin {
    pub cli: AgentCli,
    pub version: &'static str,
    pub artifact: pins::Artifact,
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
            if target == Target::LinuxX64 {
                executable(dest, "codex-resources/bwrap", target)?;
            }
            let triple = match target {
                Target::LinuxX64 => "x86_64-unknown-linux-musl",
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
pub fn verify_active(root: &Path, pin: Pin) -> Result<(), String> {
    check_version(
        pin.cli,
        &root.join("bin").join(pin.cli.folder()),
        pin.version,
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
