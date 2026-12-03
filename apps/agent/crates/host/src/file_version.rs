//! Run one checked executable under its non-root owner and report only a version verdict.

use std::{
    fs::File,
    io::{self, Read as _},
    os::unix::fs::MetadataExt as _,
    process::{Command, Stdio},
};

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{bounded, invalid, parse, Failure, System, DIGEST};

const OUTPUT_LIMIT: u64 = 64 * 1024;
const COMMAND: &str = "/usr/bin/systemd-run";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    working_directory: String,
    sha256: String,
    uid: u32,
    gid: u32,
    probe: Probe,
    version: String,
    seconds: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Probe {
    LongVersion,
    ShortVersion,
    VersionSubcommand,
    Help,
}

impl Probe {
    const fn argument(&self) -> &'static str {
        match self {
            Self::LongVersion => "--version",
            Self::ShortVersion => "-V",
            Self::VersionSubcommand => "version",
            Self::Help => "--help",
        }
    }
}

fn failed() -> Failure {
    Failure::new(
        "file.version_failed",
        "the checked executable did not confirm the requested version",
    )
}

/// Check the digest, Unix owner and execute bit before running the exact argv with a bounded lifetime.
/// Neither stream of the program's output appears in the receipt.
///
/// # Errors
///
/// Refuses malformed input, a different file, a privileged identity or an unsuccessful version verdict.
pub fn file_version_check(system: &impl System, value: &serde_json::Value) -> Result<u32, Failure> {
    check(system, value, observe)
}

fn check(
    system: &impl System,
    value: &serde_json::Value,
    run: impl FnOnce(u8, &[String]) -> io::Result<(Vec<u8>, Vec<u8>)>,
) -> Result<u32, Failure> {
    let input: Input = parse(value)?;
    if !bounded(&input.path)
        || !bounded(&input.working_directory)
        || !input
            .path
            .strip_prefix(&input.working_directory)
            .is_some_and(|suffix| suffix.starts_with('/'))
        || !DIGEST.is_match(&input.sha256)
        || input.uid == 0
        || input.gid == 0
        || input.uid == u32::MAX
        || input.gid == u32::MAX
        || !(1..=10).contains(&input.seconds)
        || input.version.is_empty()
        || input.version.len() > 64
        || !input
            .version
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
    {
        return Err(invalid("checked executable"));
    }
    let root = rustix::fs::open(
        system.root(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| failed())?;
    let pin = || -> Result<_, Failure> {
        let file = openat2(
            &root,
            input.path.trim_start_matches('/'),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        )
        .map_err(|_| failed())?;
        let mut file = File::from(file);
        let meta = file.metadata().map_err(|_| failed())?;
        if !meta.is_file()
            || meta.uid() != input.uid
            || meta.gid() != input.gid
            || meta.mode() & 0o100 == 0
            || meta.mode() & 0o6022 != 0
            || meta.len() > 256 * 1024 * 1024
        {
            return Err(failed());
        }
        let mut hash = Sha256::new();
        let size = io::copy(
            &mut file.by_ref().take(meta.len().saturating_add(1)),
            &mut hash,
        )
        .map_err(|_| failed())?;
        if size != meta.len() || format!("{:x}", hash.finalize()) != input.sha256 {
            return Err(failed());
        }
        Ok((meta.dev(), meta.ino()))
    };
    let before = pin()?;
    let argv = vec![
        COMMAND.into(),
        "--pipe".into(),
        "--wait".into(),
        "--collect".into(),
        "--quiet".into(),
        format!("--uid={}", input.uid),
        format!("--gid={}", input.gid),
        format!(
            "--working-directory={}",
            system.path(&input.working_directory).display()
        ),
        format!("--property=RuntimeMaxSec={}s", input.seconds),
        "--property=TimeoutStopSec=1s".into(),
        "--property=NoNewPrivileges=yes".into(),
        "--property=CapabilityBoundingSet=".into(),
        "--property=RestrictNamespaces=yes".into(),
        "--".into(),
        system.path(&input.path).display().to_string(),
        input.probe.argument().into(),
    ];
    let (mut output, errors) = run(input.seconds, &argv).map_err(|_| failed())?;
    output.extend(errors);
    if !output
        .windows(input.version.len())
        .any(|part| part == input.version.as_bytes())
        || pin()? != before
    {
        return Err(failed());
    }
    Ok(0)
}

fn observe(seconds: u8, argv: &[String]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut child = Command::new("/usr/bin/timeout")
        .args(["--kill-after=1", &(u32::from(seconds) + 4).to_string()])
        .args(argv)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("stderr unavailable"))?;
    std::thread::scope(|scope| {
        let output = scope.spawn(|| bounded_output(stdout));
        let errors = scope.spawn(|| bounded_output(stderr));
        let done = child.wait()?;
        let output = output
            .join()
            .map_err(|_| io::Error::other("stdout unavailable"))??;
        let errors = errors
            .join()
            .map_err(|_| io::Error::other("stderr unavailable"))??;
        if !done.success() {
            return Err(io::Error::other("version check failed"));
        }
        Ok((output, errors))
    })
}

fn bounded_output(reader: impl io::Read) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    reader.take(OUTPUT_LIMIT + 1).read_to_end(&mut output)?;
    if u64::try_from(output.len()).map_or(true, |length| length > OUTPUT_LIMIT) {
        return Err(io::Error::other("version output exceeded its bound"));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn checks_digest_owner_and_version_without_exposing_program_output() {
        let scratch = tempfile::tempdir().unwrap();
        let executable = scratch.path().join("tool");
        std::fs::write(&executable, b"fixture program").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let metadata = executable.metadata().unwrap();
        if metadata.uid() == 0 || metadata.gid() == 0 {
            return;
        }
        let system = crate::NodeSystem::new(scratch.path());
        let mut input = serde_json::json!({
            "path": executable, "working_directory": scratch.path(),
            "uid": metadata.uid(), "gid": metadata.gid(),
            "sha256": format!("{:x}", Sha256::digest(b"fixture program")),
            "probe": "long_version", "version": "2.3.4", "seconds": 10,
        });
        assert_eq!(
            check(&system, &input, |seconds, argv| {
                assert_eq!(seconds, 10);
                assert_eq!(argv[0], COMMAND);
                assert!(argv.contains(&format!("--uid={}", metadata.uid())));
                assert!(argv.contains(&"--property=NoNewPrivileges=yes".to_owned()));
                assert_eq!(
                    &argv[argv.len() - 2..],
                    [executable.display().to_string(), "--version".to_owned()]
                );
                Ok((Vec::new(), b"private diagnostic 2.3.4".to_vec()))
            }),
            Ok(0)
        );
        let failure = check(&system, &input, |_, _| {
            Ok((b"private diagnostic".to_vec(), Vec::new()))
        })
        .unwrap_err();
        assert_eq!(failure.code, "file.version_failed");
        assert!(!failure.detail.contains("private diagnostic"));
        input["sha256"] = serde_json::json!("a".repeat(64));
        assert_eq!(
            check(&system, &input, |_, _| panic!("unverified executable"))
                .unwrap_err()
                .code,
            "file.version_failed"
        );
        input["uid"] = serde_json::json!(0);
        assert_eq!(
            check(&system, &input, |_, _| panic!("privileged account"))
                .unwrap_err()
                .code,
            "host.input_invalid"
        );
    }

    #[test]
    fn refuses_order_supplied_arguments_and_unknown_probes() {
        let input = serde_json::json!({
            "path": "/release/tool", "working_directory": "/release",
            "uid": 1000, "gid": 1000, "sha256": "a".repeat(64),
            "probe": "long_version", "version": "2.3.4", "seconds": 10,
        });
        let mut arbitrary = input.clone();
        arbitrary["args"] = serde_json::json!(["--arbitrary"]);
        assert!(serde_json::from_value::<Input>(arbitrary).is_err());
        let mut unknown = input;
        unknown["probe"] = serde_json::json!("--arbitrary");
        assert!(serde_json::from_value::<Input>(unknown).is_err());
    }

    #[test]
    fn bounds_both_streams() {
        assert!(bounded_output(io::repeat(b'x').take(OUTPUT_LIMIT)).is_ok());
        assert!(bounded_output(io::repeat(b'x').take(OUTPUT_LIMIT + 1)).is_err());
    }
}
