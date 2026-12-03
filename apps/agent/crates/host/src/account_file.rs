//! Converge a regular file using an admitted local account's filesystem access.

use std::fs::{self, Metadata};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use zeroize::Zeroizing;

use crate::{bounded, invalid, sha256, BlobRef, Exit, Failure, System, NAME};

const SECONDS: u32 = 15;
const MAX_BYTES: usize = 1024 * 1024;
const FAILED: &str = "file.account_write_failed";

fn failed() -> Failure {
    Failure::new(FAILED, "the admitted account could not converge the file")
}

struct Writer<'a, S> {
    system: &'a S,
    user: &'a str,
}

impl<S: System> Writer<'_, S> {
    fn call(&self, command: &[&str], stdin: Option<&[u8]>) -> Result<Exit, Failure> {
        let argv = ["/usr/sbin/runuser", "-u", self.user, "--"]
            .into_iter()
            .chain(command.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        self.system
            .exec(SECONDS, &argv, stdin)
            .map_err(|_| failed())
    }

    fn run(&self, command: &[&str]) -> Result<Vec<u8>, Failure> {
        let answer = self.call(command, None)?;
        if answer.code != Some(0) {
            return Err(failed());
        }
        Ok(answer.stdout)
    }

    fn write(&self, path: &str, bytes: &[u8]) -> Result<(), Failure> {
        let output = format!("of={path}");
        let answer = self.call(
            &[
                "/usr/bin/dd",
                "status=none",
                "conv=nocreat,fsync",
                "oflag=nofollow,nonblock",
                &output,
            ],
            Some(bytes),
        )?;
        if answer.code != Some(0) {
            return Err(failed());
        }
        Ok(())
    }

    fn digest(&self, path: &str) -> Result<String, Failure> {
        let output = self.run(&["/usr/bin/sha256sum", "--zero", "--", path])?;
        let result = output.get(..64).ok_or_else(failed)?;
        String::from_utf8(result.to_vec()).map_err(|_| failed())
    }

    fn publish(
        &self,
        path: &str,
        bytes: &[u8],
        old: Option<&Metadata>,
        mode: u32,
    ) -> Result<(), Failure> {
        let template = format!("{path}.new.XXXXXXXXXX");
        let temporary = self.run(&["/usr/bin/mktemp", "--", &template])?;
        let temporary = std::str::from_utf8(&temporary)
            .ok()
            .and_then(|value| value.strip_suffix('\n'))
            .filter(|value| {
                bounded(value)
                    && value
                        .strip_prefix(&template[..template.len() - 10])
                        .is_some_and(|suffix| {
                            suffix.len() == 10
                                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
                        })
            })
            .ok_or_else(failed)?;
        let outcome = self.publish_staged(path, temporary, bytes, old, mode);
        self.run(&["/usr/bin/rm", "-f", "--", temporary])?;
        outcome
    }

    fn publish_staged(
        &self,
        path: &str,
        staged: &str,
        bytes: &[u8],
        old: Option<&Metadata>,
        mode: u32,
    ) -> Result<(), Failure> {
        self.write(staged, bytes)?;
        let mode = format!("{mode:04o}");
        let keeps_group = match old {
            Some(old) => {
                self.call(
                    &["/usr/bin/chgrp", "--", &old.gid().to_string(), staged],
                    None,
                )?
                .code
                    == Some(0)
            }
            None => true,
        };
        if keeps_group {
            self.run(&["/usr/bin/chmod", "--", &mode, staged])?;
            if self
                .call(
                    &["/usr/bin/mv", "--no-copy", "-T", "--", staged, path],
                    None,
                )?
                .code
                == Some(0)
            {
                return Ok(());
            }
        }

        // The stock account writer can preserve an existing group by updating the file in place
        // when changing the staged file's group or renaming over a mount is refused.
        let Some(old) = old else {
            return Err(failed());
        };
        let current = fs::symlink_metadata(path).map_err(|_| failed())?;
        if !crate::conditional::same_revision(old, &current) {
            return Err(failed());
        }
        self.write(path, bytes)?;
        self.run(&["/usr/bin/chmod", "--", &mode, path])?;
        Ok(())
    }
}

pub(crate) fn ensure(
    system: &impl System,
    path: &str,
    user: &str,
    uid: u32,
    mode: u32,
    content: &BlobRef,
) -> Result<u32, Failure> {
    if !bounded(path) || !NAME.is_match(user) || [0, u32::MAX].contains(&uid) {
        return Err(invalid("account file"));
    }
    if system.user(user).map_err(|_| failed())? != uid {
        return Err(failed());
    }
    let dest = system.path(path);
    let path = dest.to_str().ok_or_else(failed)?;
    let writer = Writer { system, user };
    let (before, remove_link) = match fs::symlink_metadata(path) {
        Ok(observed)
            if observed.is_file()
                && observed.uid() == uid
                && usize::try_from(observed.len()).is_ok_and(|length| length <= MAX_BYTES) =>
        {
            (Some(observed), false)
        }
        Ok(observed) if observed.is_symlink() => (None, true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (None, false),
        Ok(_) | Err(_) => return Err(failed()),
    };
    if let Some(old) = &before {
        if writer.digest(path)? == content.blob.sha256 && old.mode() & 0o7777 == mode {
            return Ok(0);
        }
    }
    let bytes = Zeroizing::new(content.private_bytes(system)?);
    if bytes.len() > MAX_BYTES {
        return Err(invalid("account file content exceeds its bound"));
    }
    if remove_link {
        writer.run(&["/usr/bin/rm", "--", path])?;
    }
    let parent = Path::new(path)
        .parent()
        .and_then(Path::to_str)
        .ok_or_else(failed)?;
    writer.run(&["/usr/bin/mkdir", "-p", "--", parent])?;
    writer.publish(path, &bytes, before.as_ref(), mode)?;
    let after = fs::symlink_metadata(path).map_err(|_| failed())?;
    if !after.is_file()
        || after.uid() != uid
        || after.mode() & 0o7777 != mode
        || before
            .as_ref()
            .is_some_and(|previous| previous.gid() != after.gid())
        || writer.digest(path)? != sha256(&bytes)
    {
        return Err(failed());
    }
    Ok(1)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use serde_json::json;

    use crate::{file_ensure, sha256, Exit, System};

    struct Scratch {
        root: tempfile::TempDir,
        refuse_group_change: bool,
    }

    impl System for Scratch {
        fn root(&self) -> &Path {
            self.root.path()
        }

        fn run(&self, _: u32, _: &[String]) -> Result<String, String> {
            unreachable!()
        }

        fn run_clean(&self, _: std::time::Duration, _: &[String]) -> Result<String, String> {
            unreachable!()
        }

        fn status(&self, _: u32, _: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
            unreachable!()
        }

        fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
            unreachable!()
        }

        fn exec(
            &self,
            seconds: u32,
            argv: &[String],
            stdin: Option<&[u8]>,
        ) -> Result<Exit, String> {
            if !argv.starts_with(&crate::strings(&[
                "/usr/sbin/runuser",
                "-u",
                "writer",
                "--",
            ])) {
                return Err(format!("unexpected writer command: {argv:?}"));
            }
            if self.refuse_group_change && argv[4] == "/usr/bin/chgrp" {
                return Ok(Exit {
                    code: Some(1),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
            crate::NodeSystem::new(self.root()).exec(seconds, &argv[4..], stdin)
        }

        fn user(&self, name: &str) -> Result<u32, String> {
            if name != "writer" {
                return Err(format!("unexpected writer name: {name}"));
            }
            Ok(rustix::process::getuid().as_raw())
        }

        fn blob(&self, digest: &str) -> Result<Vec<u8>, String> {
            if digest != sha256(b"replacement") {
                return Err(format!("unexpected fixture digest: {digest}"));
            }
            Ok(b"replacement".to_vec())
        }
    }

    fn input() -> serde_json::Value {
        json!({
            "state": "account_file",
            "path": "/env",
            "user": "writer",
            "uid": rustix::process::getuid().as_raw(),
            "mode": "0640",
            "content": {"blob": {"sha256": sha256(b"replacement")}},
        })
    }

    #[test]
    fn account_file_replaces_a_link_without_touching_its_target_and_repeats_cleanly() {
        let system = Scratch {
            root: tempfile::tempdir().unwrap(),
            refuse_group_change: false,
        };
        let dest = system.path("/env");
        let other = system.path("/outside");
        std::fs::write(&other, b"preserve").unwrap();
        std::os::unix::fs::symlink(&other, &dest).unwrap();
        assert_eq!(file_ensure(&system, &input()).unwrap(), 1);
        assert!(!dest.is_symlink());
        assert_eq!(std::fs::read(&other).unwrap(), b"preserve");
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
        assert_eq!(file_ensure(&system, &input()).unwrap(), 0);
        assert_eq!(std::fs::read_dir(system.root()).unwrap().count(), 2);
    }

    #[test]
    fn account_file_preserves_the_inode_when_the_account_cannot_set_the_staged_group() {
        use std::os::unix::fs::MetadataExt as _;

        let system = Scratch {
            root: tempfile::tempdir().unwrap(),
            refuse_group_change: true,
        };
        let dest = system.path("/env");
        std::fs::write(&dest, b"old bytes are longer").unwrap();
        let before = dest.metadata().unwrap();
        assert_eq!(file_ensure(&system, &input()).unwrap(), 1);
        let after = dest.metadata().unwrap();
        assert_eq!(
            (after.ino(), after.uid(), after.gid()),
            (before.ino(), before.uid(), before.gid())
        );
        assert_eq!(after.mode() & 0o7777, 0o640);
        assert_eq!(std::fs::read(&dest).unwrap(), b"replacement");
        assert_eq!(std::fs::read_dir(system.root()).unwrap().count(), 1);
    }

    #[test]
    fn account_file_private_content_lives_only_for_its_blocking_order() {
        let cache = tempfile::tempdir().unwrap();
        let system = crate::NodeSystem::new(cache.path());
        let digest = sha256(b"replacement");
        std::fs::write(cache.path().join(&digest), b"replacement").unwrap();
        assert!(system.private_blob(&digest).is_err());
        crate::NodeSystem::with_private_blob(digest.clone(), b"replacement".to_vec(), || {
            assert_eq!(system.private_blob(&digest).unwrap(), b"replacement");
            assert!(system.private_blob(&sha256(b"other")).is_err());
        });
        assert!(system.private_blob(&digest).is_err());
    }
}
