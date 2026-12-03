//! Fixed local Conn Server and T3 session calls under the admitted numeric guest account.

use std::path::Path;
use std::time::Duration;

use rustix::fs::{fstat, fstatvfs, FileType, StatVfsMountFlags};
use serde::Deserialize;
use serde_json::Value;

use crate::at::At;
use crate::guest::{read_plain, Found, Guest};
use crate::{bounded, invalid, strings, Failure, System};

const SECONDS: u32 = 15;
const CODE: &str = "conn.guest_session_failed";
const MAX_ANSWER: usize = 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionRequest {
    pub(crate) binary: String,
    pub(crate) home: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) environment_id: String,
    pub(crate) session: crate::conn::SessionTerms,
}

pub(crate) struct Server<'a, S> {
    system: &'a S,
    at: &'a At,
    guest: Guest,
    binary: &'a str,
    home: &'a str,
    environment_id: &'a str,
    uid: u32,
    gid: u32,
}

impl<'a, S: System> Server<'a, S> {
    pub(crate) fn open(system: &'a S, at: &'a At, request: &'a SessionRequest) -> Result<Self, Failure> {
        let SessionRequest {
            binary,
            home,
            uid,
            gid,
            environment_id,
            ..
        } = request;
        Self::open_target(system, at, binary, home, *uid, *gid, environment_id)
    }

    pub(crate) fn open_target(
        system: &'a S, at: &'a At, binary: &'a str, home: &'a str, uid: u32, gid: u32, environment_id: &'a str,
    ) -> Result<Self, Failure> {
        let known_binary = matches!(
            Path::new(binary).file_name().and_then(|name| name.to_str()),
            Some("conn-server" | "t3")
        );
        let environment_valid = (1..=255).contains(&environment_id.len())
            && environment_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._:-".contains(&byte));
        if !bounded(binary)
            || !bounded(home)
            || !known_binary
            || uid == 0
            || gid == 0
            || !environment_valid
        {
            return Err(invalid("guest binary, home, uid, gid or environment_id"));
        }
        let guest = at
            .guest_with(system, |argv| {
                At::query_local(system, Duration::from_secs(u64::from(SECONDS)), argv)
            })
            .map_err(|_| Failure::new(CODE, "the local guest could not be verified"))?;
        Ok(Self {
            system,
            at,
            guest,
            binary,
            home,
            environment_id,
            uid,
            gid,
        })
    }

    pub(crate) fn check_binary(&self) -> Result<(), Failure> {
        let untrusted = || {
            Failure::new(
                "conn.binary_untrusted",
                "the guest binary path is not a trusted regular file",
            )
        };
        for (index, path) in Path::new(self.binary).ancestors().enumerate() {
            if path == Path::new("/") {
                break;
            }
            let fd = self
                .guest
                .entry_across_mounts(path.to_str().ok_or_else(untrusted)?)
                .map_err(|_| untrusted())?
                .ok_or_else(untrusted)?;
            let info = fstat(&fd).map_err(|_| untrusted())?;
            let guest_root = self
                .guest
                .guest_ids(info.st_uid, info.st_gid)
                .is_ok_and(|(uid, _)| uid == 0);
            // Nested development hosts expose Orbit's shared agent folder as an unshifted
            // read-only mount. Its files are owned by host root outside the guest's ID map.
            let shared_root = info.st_uid == 0
                && fstatvfs(&fd).is_ok_and(|fs| fs.f_flag.contains(StatVfsMountFlags::RDONLY));
            let kind = if index == 0 {
                FileType::RegularFile
            } else {
                FileType::Directory
            };
            if !(guest_root || shared_root)
                || info.st_mode & 0o022 != 0
                || FileType::from_raw_mode(info.st_mode) != kind
            {
                return Err(untrusted());
            }
        }
        Ok(())
    }

    pub(crate) fn check_environment(&self) -> Result<(), Failure> {
        let changed = || {
            Failure::new(
                "conn.environment_changed",
                "the guest home did not hold the expected environment",
            )
        };
        let path = format!("{}/userdata", self.home);
        let folder = self
            .guest
            .entry_across_mounts(&path)
            .map_err(|_| changed())?
            .ok_or_else(changed)?;
        let Found::Plain(file) =
            read_plain(&folder, "environment-id", 256).map_err(|_| changed())?
        else {
            return Err(changed());
        };
        if std::str::from_utf8(&file.bytes).ok().map(str::trim) != Some(self.environment_id) {
            return Err(changed());
        }
        Ok(())
    }

    pub(crate) fn still(&self) -> Result<(), Failure> {
        self.at
            .still_with(&self.guest, |argv| {
                At::query_local(self.system, Duration::from_secs(u64::from(SECONDS)), argv)
            })
            .map_err(|_| Failure::new(CODE, "the guest changed during the session call"))
    }

    pub(crate) fn network(&self) -> Result<std::os::fd::OwnedFd, String> {
        self.guest.network(self.system)
    }

    pub(crate) fn guest(&self) -> &Guest {
        &self.guest
    }

    pub(crate) fn version(&self) -> Result<String, Failure> {
        let version = self.command("conn.version.read", &["--version"], false)?;
        String::from_utf8(version).map(|version| version.trim().to_owned())
            .map_err(|_| Failure::new(CODE, "the guest server version could not be read"))
    }

    pub(crate) fn revoke(&self, witness: &str) -> Result<(), Failure> {
        self.command("conn.session.revoke", &["auth", "session", "revoke", witness], true).map(|_| ())
    }

    pub(crate) fn json(&self, operation: &'static str, words: &[&str]) -> Result<Value, Failure> {
        let bytes = self.command(operation, words, true)?;
        serde_json::from_slice(&bytes).map_err(|_| command_failed(operation))
    }

    fn command(&self, operation: &'static str, words: &[&str], base_dir: bool) -> Result<Vec<u8>, Failure> {
        self.check_binary()?;
        self.check_environment()?;
        self.still()?;
        let mut argv = vec![self.binary.to_owned()];
        argv.extend(strings(words));
        if base_dir {
            argv.extend(strings(&["--base-dir", self.home]));
        }
        let call = self.at.exec_account(
            Duration::from_secs(u64::from(SECONDS)),
            self.uid,
            self.gid,
            &argv,
        );
        let failed = || command_failed(operation);
        let answer = self
            .system
            .exec_bounded(SECONDS, &call, MAX_ANSWER)
            .map_err(|_| failed())?;
        self.still().map_err(|_| failed())?;
        self.check_environment().map_err(|_| failed())?;
        if answer.code != Some(0) {
            return Err(failed());
        }
        Ok(answer.stdout)
    }
}

fn command_failed(operation: &'static str) -> Failure {
    let code = if operation == "conn.session.issue" {
        "conn.issue_outcome_unknown"
    } else {
        CODE
    };
    Failure::new(code, format!("{operation} gave no verified answer"))
}

pub(crate) fn uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}
