//! Fixed local Conn Server and T3 session calls under the admitted numeric guest account.
//!
//! The guest is found and rechecked through the Node's own Incus REST API ([`crate::System::local_incus`]), never the
//! `incus` CLI. Each call runs through the exec API with websockets: its output, which may hold a session token, stays in
//! memory and is never recorded to a file on the Node. The call runs as `/usr/bin/env -i <binary> …` in the guest: Incus
//! always adds its default and instance `environment.*` variables, and `env -i` is the only way to give the server an empty
//! environment. The time limit is the exec's deadline, which kills a call still running.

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
/// What gives the server an empty environment inside the guest.
const ENV: &str = "/usr/bin/env";

/// `incus query <path>` through the REST API: `argv` is the `[incus, "query", path]` the guest lookup names.
fn native_query(incus: &dyn crate::LocalIncus, argv: &[String]) -> Result<String, String> {
    match argv {
        [_, query, path] if query == "query" => incus.query(path, Duration::from_secs(u64::from(SECONDS))),
        _ => Err("invalid Incus query".to_owned()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionRequest {
    pub(crate) binary: String,
    pub(crate) home: String,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
    pub(crate) environment_id: String,
    pub(crate) session: crate::conn::SessionTerms,
    /// The guest loopback port to verify the issued session against.
    pub(crate) verify_port: Option<u16>,
    #[serde(default)]
    pub(crate) resolve_links: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProjectRequest {
    pub(crate) server: GuestTarget,
    pub(crate) workspace: String,
    pub(crate) title: String,
    pub(crate) marker: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GuestTarget {
    binary: String,
    home: String,
    uid: u32,
    gid: u32,
    environment_id: String,
    #[serde(default)]
    resolve_links: bool,
}

struct Identity<'a> {
    binary: &'a str,
    home: &'a str,
    uid: u32,
    gid: u32,
    environment_id: &'a str,
    resolve_links: bool,
}

pub(crate) struct Server<'a, S> {
    system: &'a S,
    incus: Box<dyn crate::LocalIncus + 'a>,
    at: &'a At,
    guest: Guest,
    binary: &'a str,
    home: &'a str,
    environment_id: &'a str,
    resolve_links: bool,
    uid: u32,
    gid: u32,
}

impl<'a, S: System> Server<'a, S> {
    pub(crate) fn open(
        system: &'a S,
        at: &'a At,
        request: &'a SessionRequest,
    ) -> Result<Self, Failure> {
        Self::open_identity(
            system,
            at,
            &Identity {
                binary: &request.binary,
                home: &request.home,
                uid: request.uid,
                gid: request.gid,
                environment_id: &request.environment_id,
                resolve_links: request.resolve_links,
            },
        )
    }

    pub(crate) fn open_project(
        system: &'a S,
        at: &'a At,
        request: &'a GuestTarget,
    ) -> Result<Self, Failure> {
        Self::open_identity(
            system,
            at,
            &Identity {
                binary: &request.binary,
                home: &request.home,
                uid: request.uid,
                gid: request.gid,
                environment_id: &request.environment_id,
                resolve_links: request.resolve_links,
            },
        )
    }

    pub(crate) fn open_target(
        system: &'a S, at: &'a At, binary: &'a str, home: &'a str, uid: u32, gid: u32, environment_id: &'a str,
    ) -> Result<Self, Failure> {
        Self::open_identity(
            system,
            at,
            &Identity {
                binary,
                home,
                uid,
                gid,
                environment_id,
                resolve_links: false,
            },
        )
    }

    fn call(&self, operation: &'static str, words: &[&str]) -> Result<Vec<u8>, Failure> {
        self.command(operation, words, true)
    }

    fn open_identity(system: &'a S, at: &'a At, identity: &Identity<'a>) -> Result<Self, Failure> {
        let Identity {
            binary,
            home,
            uid,
            gid,
            environment_id,
            resolve_links,
        } = *identity;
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
        let incus = system.local_incus();
        let guest = at
            .guest_with(system, |argv| native_query(&*incus, argv))
            .map_err(|_| Failure::new(CODE, "the local guest could not be verified"))?;
        Ok(Self {
            system,
            incus,
            at,
            guest,
            binary,
            home,
            environment_id,
            resolve_links,
            uid,
            gid,
        })
    }

    fn checked_binary(&self) -> Result<String, Failure> {
        use std::collections::VecDeque;
        let untrusted = || Failure::new("conn.binary_untrusted", "the guest binary path is not a trusted regular file");
        let mut pending = self.binary.split('/').filter(|part| !part.is_empty())
            .map(str::to_owned).collect::<VecDeque<_>>();
        let mut names = Vec::<String>::new();
        let mut link_count = 0;
        while let Some(part) = pending.pop_front() {
            if part == ".." {
                names.pop().ok_or_else(untrusted)?;
                continue;
            }
            if part.is_empty() || part == "." {
                continue;
            }
            names.push(part);
            let path = format!("/{}", names.join("/"));
            let fd = self.guest.entry_across_mounts(&path).map_err(|_| untrusted())?.ok_or_else(untrusted)?;
            let info = fstat(&fd).map_err(|_| untrusted())?;
            let guest_root = self.guest.guest_ids(info.st_uid, info.st_gid).is_ok_and(|(uid, _)| uid == 0);
            let shared_root = info.st_uid == 0
                && fstatvfs(&fd).is_ok_and(|fs| fs.f_flag.contains(StatVfsMountFlags::RDONLY));
            if !(guest_root || shared_root) {
                return Err(untrusted());
            }
            match FileType::from_raw_mode(info.st_mode) {
                FileType::Symlink if self.resolve_links && link_count < 16 => {
                    link_count += 1;
                    names.pop();
                    let link = rustix::fs::readlinkat(&fd, "", Vec::new()).map_err(|_| untrusted())?;
                    let target = link.to_str().map_err(|_| untrusted())?;
                    if target.starts_with('/') {
                        names.clear();
                    }
                    for part in target.split('/').rev() {
                        pending.push_front(part.to_owned());
                    }
                }
                FileType::RegularFile if pending.is_empty() && info.st_mode & 0o022 == 0 => return Ok(path),
                FileType::Directory if info.st_mode & 0o022 == 0 => {}
                _ => return Err(untrusted()),
            }
        }
        Err(untrusted())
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

    pub(crate) fn verify_session(
        &self,
        port: u16,
        token: &str,
        expires_at: &str,
        expected_scopes: &[String],
    ) -> Result<(), Failure> {
        use zeroize::Zeroizing;
        let failed = || Failure::new("conn.issue_outcome_unknown", "the issued session did not authenticate with its admitted identity and scope");
        let still = || self.still().map_err(|_| failed());
        let url = format!("http://127.0.0.1:{port}/api/auth/session");
        let call = strings(&[ENV, "-i", "/usr/bin/curl", "-q", "--fail", "--silent", "--noproxy", "*",
            "--max-redirs", "0", "--proto", "=http", "--max-filesize", "16384", "--header", "@-", "--", &url]);
        let auth = Zeroizing::new(format!("Authorization: Bearer {token}\n"));
        still()?;
        let answer = self.exec(&call, Some(auth.as_bytes()), Duration::from_secs(6), 16385).map_err(|_| failed())?;
        still()?;
        self.check_environment().map_err(|_| failed())?;
        if answer.code != Some(0) || answer.stdout.len() > 16384 {
            return Err(failed());
        }
        let answer: Value = serde_json::from_slice(&answer.stdout).map_err(|_| failed())?;
        let mut scopes: Vec<String> = serde_json::from_value(answer["scopes"].clone()).map_err(|_| failed())?;
        let mut expected = expected_scopes.to_vec();
        scopes.sort_unstable();
        expected.sort_unstable();
        if answer["authenticated"] != true || answer["expiresAt"] != expires_at || scopes != expected
        {
            return Err(failed());
        }
        Ok(())
    }

    pub(crate) fn project_ensure(&self, workspace: &str, title: &str, marker: Option<&str>) -> Result<u32, Failure> {
        let failed = || Failure::new("conn.project_failed", "the guest project could not be verified");
        let entry = self.guest.entry_across_mounts(workspace).map_err(|_| failed())?.ok_or_else(failed)?;
        let metadata = fstat(&entry).map_err(|_| failed())?;
        if FileType::from_raw_mode(metadata.st_mode) != FileType::Directory {
            return Err(failed());
        }
        let listed = || {
            self.check_environment()?;
            let parent = format!("{}/userdata", self.home);
            let folder = self.guest.entry_across_mounts(&parent).map_err(|_| failed())?.ok_or_else(failed)?;
            let projects = match read_plain(&folder, "projects.json", MAX_ANSWER).map_err(|_| failed())? {
                Found::Absent => return Ok(false),
                Found::Plain(file) => serde_json::from_slice::<Vec<Value>>(&file.bytes).map_err(|_| failed())?,
                Found::Other(_) => return Err(failed()),
            };
            Ok::<_, Failure>(projects.iter().any(|project| {
                project["workspaceRoot"] == workspace && project["title"] == title
            }))
        };
        let registered = listed()?;
        let location = marker.map(|path| {
            self.guest.place(self.system, path, 8192).map_err(|_| failed())?.ok_or_else(failed)
        }).transpose()?;
        let ids = location.as_ref().map(|_| self.guest.host_ids(crate::Ids {
            uid: self.uid, gid: self.gid, mode: 0o600,
        }).map_err(|_| failed())).transpose()?;
        if let Some((place, ids)) = location.as_ref().zip(ids.as_ref()) {
            match &place.entry {
                crate::guest::Entry::Absent => {}
                crate::guest::Entry::File(file) if registered && file.uid == ids.uid
                    && file.gid == ids.gid && file.mode == ids.mode && file.links == 1 => return Ok(0),
                _ => return Err(failed()),
            }
        } else if registered {
            return Ok(0);
        }
        let output = self.call("conn.project.add", &["project", "add", workspace, "--title", title])?;
        if !listed()? {
            return Err(failed());
        }
        if let Some((place, ids)) = location.zip(ids) {
            let line = std::str::from_utf8(&output).map_err(|_| failed())?.trim();
            if line.len() > 8191 || !line.starts_with("Added project ") || line.chars().any(char::is_control) {
                return Err(failed());
            }
            self.still().map_err(|_| failed())?;
            let marker = format!("{line}\n");
            let result = crate::guest::replace_entry(
                self.system, &place.folder, &place.leaf, marker.as_bytes(), ids, None, 8192,
            ).map_err(|_| failed())?;
            if !matches!(result, crate::guest::Swap::Replaced(_)) {
                return Err(failed());
            }
        }
        Ok(1)
    }

    pub(crate) fn still(&self) -> Result<(), Failure> {
        self.at
            .still_with(&self.guest, |argv| native_query(&*self.incus, argv))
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

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    fn command(
        &self,
        operation: &'static str,
        words: &[&str],
        base_dir: bool,
    ) -> Result<Vec<u8>, Failure> {
        let binary = self.checked_binary()?;
        self.check_environment()?;
        self.still()?;
        let mut argv = strings(&[ENV, "-i", &binary]);
        argv.extend(strings(words));
        if base_dir {
            argv.extend(strings(&["--base-dir", self.home]));
        }
        let failed = || command_failed(operation);
        let answer = self
            .exec(&argv, None, Duration::from_secs(u64::from(SECONDS)), MAX_ANSWER)
            .map_err(|_| failed())?;
        self.still().map_err(|_| failed())?;
        self.check_environment().map_err(|_| failed())?;
        if answer.code != Some(0) {
            return Err(failed());
        }
        Ok(answer.stdout)
    }
}

impl<S: System> Server<'_, S> {
    /// Runs `argv` in the guest as the admitted account, in `/`, through the exec API within `limit`.
    fn exec(&self, argv: &[String], stdin: Option<&[u8]>, limit: Duration, max_output: usize) -> Result<crate::Exit, String> {
        let command = orbit_executor_incus::LocalCommand { argv, uid: self.uid, gid: self.gid, cwd: "/", stdin, max_output };
        self.incus.exec(self.at.project(), self.at.name(), &command, limit)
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
