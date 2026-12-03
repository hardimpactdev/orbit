//! Private transport on the authorized SSH identity holder.
use std::{io::Write, net::IpAddr, path::Path, process::Stdio, time::Duration};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::{Instant, timeout_at},
};

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReadError {
    Invalid,
    PinMismatch,
    Deadline,
    Transport,
    Output,
}

/// The Gateway resolves and authorizes these endpoints before dispatch.
pub(crate) struct Endpoint<'a> {
    host: &'a str,
    port: u16,
    user: &'a str,
}

impl<'a> Endpoint<'a> {
    pub(crate) fn new(host: &'a str, port: u16, user: &'a str) -> Result<Self, ReadError> {
        let dns = !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(|label| {
                (1..=63).contains(&label.len())
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            });
        if port == 0
            || !(dns || host.parse::<IpAddr>().is_ok())
            || !(1..=64).contains(&user.len())
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(ReadError::Invalid);
        }
        Ok(Self { host, port, user })
    }

    pub(crate) fn is_managed(&self, address: IpAddr, bootstrap: &Self) -> bool {
        self.port == 22 && self.host.parse() == Ok(address) && self.user == bootstrap.user
    }
}

pub(crate) struct HostKey {
    algorithm: &'static str,
    encoded: String,
    fingerprint: String,
}

impl HostKey {
    pub(crate) fn approved(key: &str, fingerprint: &str) -> Result<Self, ReadError> {
        let mut fields = key.split_ascii_whitespace();
        let algorithm = match fields.next() {
            Some("ssh-ed25519") => "ssh-ed25519",
            Some("ssh-rsa") => "ssh-rsa",
            Some("ecdsa-sha2-nistp256") => "ecdsa-sha2-nistp256",
            Some("ecdsa-sha2-nistp384") => "ecdsa-sha2-nistp384",
            Some("ecdsa-sha2-nistp521") => "ecdsa-sha2-nistp521",
            _ => return Err(ReadError::Invalid),
        };
        let encoded = fields
            .next()
            .filter(|s| s.len() <= 8192)
            .ok_or(ReadError::Invalid)?;
        if fields.next().is_some() {
            return Err(ReadError::Invalid);
        }
        let blob = STANDARD.decode(encoded).map_err(|_| ReadError::Invalid)?;
        let name = algorithm.as_bytes();
        if blob.get(..4) != Some(&(name.len() as u32).to_be_bytes())
            || blob.get(4..4 + name.len()) != Some(name)
            || blob.len() <= 4 + name.len()
        {
            return Err(ReadError::Invalid);
        }
        let observed = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)));
        if observed != fingerprint {
            return Err(ReadError::PinMismatch);
        }
        Ok(Self {
            algorithm,
            encoded: encoded.into(),
            fingerprint: observed,
        })
    }

    pub(crate) fn public_key(&self) -> String {
        format!("{} {}", self.algorithm, self.encoded)
    }

    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

pub(crate) async fn scan(
    endpoint: &Endpoint<'_>,
    fingerprint: &str,
    deadline: Instant,
) -> Result<HostKey, ReadError> {
    let mut command = Command::new("/usr/bin/ssh-keyscan");
    command.args([
        "-T",
        "10",
        "-p",
        &endpoint.port.to_string(),
        "-t",
        "ed25519",
        "--",
        endpoint.host,
    ]);
    let bytes = bounded(command, &[], 32 * 1024, deadline, Duration::from_secs(30)).await?;
    let output = std::str::from_utf8(&bytes).map_err(|_| ReadError::Output)?;
    output
        .lines()
        .filter_map(|line| {
            let (_, key) = line.split_once(char::is_whitespace)?;
            HostKey::approved(key, fingerprint).ok()
        })
        .next()
        .ok_or(ReadError::PinMismatch)
}

pub(crate) struct SshIdentity<'a> {
    // Configured by the control service. Never accepted from an Operation request.
    path: &'a Path,
}

impl<'a> SshIdentity<'a> {
    pub(crate) fn configured(path: &'a Path) -> Result<Self, ReadError> {
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&b'%') {
            return Err(ReadError::Invalid);
        }
        Ok(Self { path })
    }

    pub(crate) async fn matches_public_key(&self, expected: &str, deadline: Instant) -> bool {
        let mut command = Command::new("/usr/bin/ssh-keygen");
        command.args(["-y", "-P", "", "-f"]).arg(self.path);
        let Ok(bytes) = bounded(command, &[], 2048, deadline, Duration::from_secs(3)).await else {
            return false;
        };
        std::str::from_utf8(&bytes).is_ok_and(|key| {
            key.split_ascii_whitespace()
                .take(2)
                .eq(expected.split_ascii_whitespace().take(2))
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "Keep the SSH identity, peer verification, and command bounds explicit at the transport boundary"
    )]
    pub(crate) async fn read(
        &self,
        endpoint: &Endpoint<'_>,
        key: &HostKey,
        command: &str,
        input: &[u8],
        limit: u64,
        deadline: Instant,
        budget: Duration,
    ) -> Result<Vec<u8>, ReadError> {
        let mut known =
            tempfile::NamedTempFile::new_in("/tmp").map_err(|_| ReadError::Transport)?;
        writeln!(
            known,
            "orbit-admitted-peer {} {}",
            key.algorithm, key.encoded
        )
        .map_err(|_| ReadError::Transport)?;
        let known_path = known.path().to_str().ok_or(ReadError::Transport)?;
        let mut ssh = Command::new("/usr/bin/ssh");
        ssh.args([
            "-F",
            "/dev/null",
            "-T",
            "-oBatchMode=yes",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oIdentitiesOnly=yes",
            "-oIdentityAgent=none",
            "-oPreferredAuthentications=publickey",
            "-oStrictHostKeyChecking=yes",
            "-oGlobalKnownHostsFile=/dev/null",
            "-oHostKeyAlias=orbit-admitted-peer",
            "-oUpdateHostKeys=no",
            "-oVerifyHostKeyDNS=no",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oConnectTimeout=10",
            "-oConnectionAttempts=1",
            &format!("-oUserKnownHostsFile={known_path}"),
            "-p",
            &endpoint.port.to_string(),
            "-l",
            endpoint.user,
            "-i",
        ])
        .arg(self.path)
        .args(["--", endpoint.host, command]);
        bounded(ssh, input, limit, deadline, budget).await
    }
}

async fn bounded(
    mut command: Command,
    input: &[u8],
    limit: u64,
    deadline: Instant,
    budget: Duration,
) -> Result<Vec<u8>, ReadError> {
    let now = Instant::now();
    if now >= deadline {
        return Err(ReadError::Deadline);
    }
    let deadline = deadline.min(now + budget);
    timeout_at(deadline, async {
        let mut child = command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| ReadError::Transport)?;
        let mut stdin = child.stdin.take().ok_or(ReadError::Transport)?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or(ReadError::Transport)?
            .take(limit + 1);
        let mut bytes = Vec::new();
        let send = async move {
            stdin
                .write_all(input)
                .await
                .map_err(|_| ReadError::Transport)
        };
        let receive = async {
            stdout
                .read_to_end(&mut bytes)
                .await
                .map_err(|_| ReadError::Transport)?;
            if bytes.len() as u64 > limit {
                return Err(ReadError::Output);
            }
            Ok(())
        };
        tokio::try_join!(send, receive)?;
        if !child
            .wait()
            .await
            .map_err(|_| ReadError::Transport)?
            .success()
        {
            return Err(ReadError::Transport);
        }
        if Instant::now() >= deadline {
            return Err(ReadError::Deadline);
        }
        Ok(bytes)
    })
    .await
    .map_err(|_| ReadError::Deadline)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_stdout_and_times_out_a_silent_process() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut command = Command::new("/usr/bin/printf");
                command.arg("12345");
                let budget = Duration::from_secs(2);
                assert_eq!(
                    bounded(command, &[], 4, Instant::now() + budget, budget).await,
                    Err(ReadError::Output)
                );

                let mut command = Command::new("/usr/bin/sleep");
                command.arg("20");
                assert_eq!(
                    bounded(
                        command,
                        &[],
                        4,
                        Instant::now() + budget,
                        Duration::from_millis(100)
                    )
                    .await,
                    Err(ReadError::Deadline)
                );
            });
    }
}
