//! The Gateway's SSH transport: one pinned, key-only session to a node.
//!
//! Ported from the old Gateway's `families/node_tool/control_ssh.rs` (branch `feat/gateway-rust-migration`): the endpoint
//! rules, the host key check against a pinned SHA256 fingerprint, `ssh-keyscan`, the identity file rules, the `ssh`
//! options and the bounded child process. New here: the session can send the agent binary on its stdin when the remote
//! script asks for it, so node:add needs one connection.

use std::{
    io::Write as _,
    net::IpAddr,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
};
use orbit_command::BoundedCommand;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::{Instant, timeout_at},
};

/// What a session writes to the remote stdin when the remote script prints the payload's line.
#[derive(Debug, Clone, Copy)]
pub enum Payload<'a> {
    /// The bytes of a local file.
    File(&'a Path),
    /// Bytes the Gateway holds, such as a secret. They never reach a command line or the session's output.
    Bytes(&'a [u8]),
}

/// One payload and the line (`orbit:send-...`) that asks for it.
pub type Send<'a> = (&'a str, Payload<'a>);

/// The prefix of every line that asks for a payload.
const ASK: &str = "orbit:send-";

/// The most stdout or stderr a session keeps.
const OUTPUT_LIMIT: usize = 64 * 1024;

/// A node's SSH address and the user to log in as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
    pub user: String,
}

impl Endpoint {
    /// A DNS name or IP address, a port above 0 and a user of 1 to 64 letters, digits, `_` or `-` that starts with a
    /// letter or `_`.
    pub fn new(host: &str, port: u16, user: &str) -> Result<Self, String> {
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
        if !(dns || host.parse::<IpAddr>().is_ok()) {
            return Err("host must be a DNS name or an IP address".into());
        }
        if port == 0 {
            return Err("ssh_port must be 1 to 65535".into());
        }
        if !(1..=64).contains(&user.len())
            || !user.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !user
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(
                "ssh_user must be 1 to 64 letters, digits, _ or -, starting with a letter or _"
                    .into(),
            );
        }
        Ok(Self {
            host: host.into(),
            port,
            user: user.into(),
        })
    }
}

/// Whether `fingerprint` has the shape `ssh-keygen -l` prints: `SHA256:` and 32 bytes in unpadded base64.
pub fn valid_fingerprint(fingerprint: &str) -> bool {
    fingerprint
        .strip_prefix("SHA256:")
        .and_then(|b64| STANDARD_NO_PAD.decode(b64).ok())
        .is_some_and(|digest| digest.len() == 32)
}

/// A node's host key that matched the pinned fingerprint.
#[derive(Debug)]
pub struct HostKey {
    algorithm: &'static str,
    encoded: String,
}

impl HostKey {
    /// Accepts one `<algorithm> <base64>` public key whose blob names that algorithm and hashes to `fingerprint`.
    pub fn approved(key: &str, fingerprint: &str) -> Result<Self, String> {
        let mut fields = key.split_ascii_whitespace();
        let algorithm = match fields.next() {
            Some("ssh-ed25519") => "ssh-ed25519",
            Some("ssh-rsa") => "ssh-rsa",
            Some("ecdsa-sha2-nistp256") => "ecdsa-sha2-nistp256",
            Some("ecdsa-sha2-nistp384") => "ecdsa-sha2-nistp384",
            Some("ecdsa-sha2-nistp521") => "ecdsa-sha2-nistp521",
            _ => return Err("unsupported host key type".into()),
        };
        let encoded = fields
            .next()
            .filter(|s| s.len() <= 8192)
            .ok_or("host key without key data")?;
        if fields.next().is_some() {
            return Err("host key with extra fields".into());
        }
        let blob = STANDARD
            .decode(encoded)
            .map_err(|_| "host key is not base64")?;
        let name = algorithm.as_bytes();
        if blob.get(..4) != Some(&(name.len() as u32).to_be_bytes())
            || blob.get(4..4 + name.len()) != Some(name)
            || blob.len() <= 4 + name.len()
        {
            return Err("host key blob does not match its type".into());
        }
        let observed = format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(&blob)));
        if observed != fingerprint {
            return Err(format!(
                "host key {observed} does not match the pinned fingerprint"
            ));
        }
        Ok(Self {
            algorithm,
            encoded: encoded.into(),
        })
    }
}

/// Reads the node's ed25519 host key with `ssh-keyscan` and keeps it only when it matches `fingerprint`.
pub async fn scan(
    endpoint: &Endpoint,
    fingerprint: &str,
    deadline: Instant,
) -> Result<HostKey, String> {
    let mut command = BoundedCommand::new("ssh-keyscan", Duration::from_secs(30));
    command.args([
        "-T",
        "10",
        "-p",
        &endpoint.port.to_string(),
        "-t",
        "ed25519",
        "--",
        &endpoint.host,
    ]);
    let output = bounded(command, deadline).await?;
    let mut last = None;
    for line in output.lines() {
        let Some((_, key)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        match HostKey::approved(key, fingerprint) {
            Ok(key) => return Ok(key),
            Err(err) => last = Some(err),
        }
    }
    Err(last.unwrap_or_else(|| format!("no ed25519 host key from {}", endpoint.host)))
}

/// A private key the Gateway holds, named in its config. A request names it; it never carries one.
#[derive(Debug, Clone)]
pub struct Identity {
    path: PathBuf,
    public_key: String,
}

impl Identity {
    /// Loads the key at `path` (absolute, no `%`, which `ssh` would expand) and derives its public half with `ssh-keygen -y`.
    pub async fn load(path: &Path) -> Result<Self, String> {
        if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&b'%') {
            return Err(format!("{} is not an absolute key path", path.display()));
        }
        let mut command = BoundedCommand::new("ssh-keygen", Duration::from_secs(5));
        command.args(["-y", "-P", "", "-f"]).arg(path);
        let out = bounded(command, Instant::now() + Duration::from_secs(5))
            .await
            .map_err(|e| format!("read SSH key {}: {e}", path.display()))?;
        let public_key: Vec<&str> = out.split_ascii_whitespace().take(2).collect();
        if public_key.len() != 2 {
            return Err(format!("SSH key {} has no public half", path.display()));
        }
        Ok(Self {
            path: path.into(),
            public_key: public_key.join(" "),
        })
    }

    /// `<algorithm> <base64>`, without a comment.
    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    /// Runs `command` on the node as the endpoint user, over a session that trusts only `key`. When the remote side
    /// prints the line of one of `sends`, the session writes that payload to its stdin, once. Answers stdout; a failure
    /// answers the end of stderr.
    pub async fn run(
        &self,
        endpoint: &Endpoint,
        key: &HostKey,
        command: &str,
        sends: &[Send<'_>],
        deadline: Instant,
    ) -> Result<String, String> {
        let mut known = tempfile::NamedTempFile::new().map_err(|e| format!("known_hosts: {e}"))?;
        writeln!(known, "orbit-node {} {}", key.algorithm, key.encoded)
            .map_err(|e| format!("known_hosts: {e}"))?;
        let mut ssh = Command::new("ssh");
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
            "-oHostKeyAlias=orbit-node",
            "-oUpdateHostKeys=no",
            "-oVerifyHostKeyDNS=no",
            "-oClearAllForwardings=yes",
            "-oForwardAgent=no",
            "-oConnectTimeout=10",
            "-oConnectionAttempts=1",
        ])
        .arg(format!("-oUserKnownHostsFile={}", known.path().display()))
        .args(["-p", &endpoint.port.to_string(), "-l", &endpoint.user, "-i"])
        .arg(&self.path)
        .args(["--", &endpoint.host, command]);
        session(ssh, sends, deadline).await
    }
}

/// Runs a one-shot child to its end within its own limit and the deadline, through `orbit-command`: its process group is
/// killed whole when it is stopped, or when the caller drops this future. Answers its stdout, or the end of its stderr on
/// failure.
async fn bounded(mut command: BoundedCommand, deadline: Instant) -> Result<String, String> {
    let program = command.get_program().to_string_lossy().into_owned();
    let cancel = Arc::new(AtomicBool::new(false));
    let _dropped = CancelOnDrop(Arc::clone(&cancel));
    command
        .deadline(deadline.into_std())
        .cancel_on(cancel)
        .output_limit(OUTPUT_LIMIT);
    let ran = tokio::task::spawn_blocking(move || command.run())
        .await
        .map_err(|e| format!("start {program:?}: {e}"))?;
    match ran {
        Ok(out) if out.success() => Ok(out.stdout_lossy()),
        Ok(out) => Err(format!(
            "exit {}: {}",
            out.code().unwrap_or(-1),
            orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5)
        )),
        Err(orbit_command::Error::TimedOut(_) | orbit_command::Error::Cancelled(_)) => {
            Err("timed out".into())
        }
        Err(orbit_command::Error::Spawn(e)) => Err(format!("start {program:?}: {e}")),
        Err(e) => Err(format!("{program}: {e}")),
    }
}

/// Sets a run's cancellation flag when the future that waits for it is dropped.
struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Kills a session's whole process group unless the session finished: on a failure, a timeout or a dropped future. It is
/// dropped before the child, so the child is not reaped yet and the group id is still its own.
struct GroupKill(Option<libc::pid_t>);

impl GroupKill {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            // SAFETY: `kill` takes plain integers. The child, the group's leader, is not reaped yet.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
}

async fn session(
    mut command: Command,
    sends: &[Send<'_>],
    deadline: Instant,
) -> Result<String, String> {
    if Instant::now() >= deadline {
        return Err("deadline passed".into());
    }
    let mut child = command
        .kill_on_drop(true)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("start {:?}: {e}", command.as_std().get_program()))?;
    let leader = child.id().and_then(|id| libc::pid_t::try_from(id).ok());
    let mut group = GroupKill(leader);
    let mut stdin = child.stdin.take();
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let work = async {
        let out = async {
            let result: Result<String, String> = async {
                let mut reader = BufReader::new(stdout);
                let mut kept = String::new();
                let mut sent = vec![false; sends.len()];
                loop {
                    // One line at most `OUTPUT_LIMIT` bytes: a longer one is read in parts, so no line grows without bound.
                    let mut bytes = Vec::new();
                    let read = (&mut reader)
                        .take(OUTPUT_LIMIT as u64)
                        .read_until(b'\n', &mut bytes)
                        .await
                        .map_err(|e| e.to_string())?;
                    if read == 0 {
                        break;
                    }
                    if bytes.last() == Some(&b'\n') {
                        bytes.pop();
                        if bytes.last() == Some(&b'\r') {
                            bytes.pop();
                        }
                    }
                    let line = String::from_utf8_lossy(&bytes);
                    if line.starts_with(ASK) {
                        let Some(at) = sends.iter().position(|(ask, _)| *ask == line.as_ref())
                        else {
                            return Err(format!(
                                "the node asked for {line}, which this session does not hold"
                            ));
                        };
                        if std::mem::replace(&mut sent[at], true) {
                            return Err(format!("the node asked twice for {line}"));
                        }
                        let pipe = stdin.as_mut().ok_or("no stdin")?;
                        match sends[at].1 {
                            Payload::File(path) => {
                                let mut file = tokio::fs::File::open(path)
                                    .await
                                    .map_err(|e| format!("open {}: {e}", path.display()))?;
                                tokio::io::copy(&mut file, pipe)
                                    .await
                                    .map_err(|e| format!("send {}: {e}", path.display()))?;
                            }
                            Payload::Bytes(bytes) => pipe
                                .write_all(bytes)
                                .await
                                .map_err(|e| format!("send {line}: {e}"))?,
                        }
                        pipe.flush().await.map_err(|e| e.to_string())?;
                    }
                    if kept.len() + line.len() < OUTPUT_LIMIT {
                        kept.push_str(&line);
                        kept.push('\n');
                    }
                }
                Ok(kept)
            }
            .await;
            if result.is_err() {
                // The remote side may still wait for input: end it rather than wait for the deadline.
                drop(stdin.take());
                if let Some(group) = leader {
                    // SAFETY: `kill` takes plain integers. The child, the group's leader, is not reaped yet.
                    unsafe { libc::kill(-group, libc::SIGKILL) };
                }
                let _ = child.start_kill();
            }
            result
        };
        let err = async {
            // Keep the first `OUTPUT_LIMIT` bytes and drain the rest, so a noisy child never blocks on a full pipe.
            let mut bytes = Vec::new();
            let mut stderr = stderr;
            let _ = (&mut stderr)
                .take(OUTPUT_LIMIT as u64)
                .read_to_end(&mut bytes)
                .await;
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            bytes
        };
        let (out, err) = tokio::join!(out, err);
        let status = child.wait().await.map_err(|e| e.to_string())?;
        // Reaped: the group id may name another group now.
        group.disarm();
        let err = String::from_utf8_lossy(&err);
        let tail = orbit_redact::redact_tail(&err, 5);
        match out {
            Ok(out) if status.success() => Ok(out),
            Ok(_) => Err(format!("exit {}: {tail}", status.code().unwrap_or(-1))),
            Err(e) => Err(format!("{e}: {tail}")),
        }
    };
    timeout_at(deadline, work)
        .await
        .map_err(|_| "timed out".to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl";

    fn fingerprint(key: &str) -> String {
        let blob = STANDARD.decode(key.split(' ').nth(1).unwrap()).unwrap();
        format!("SHA256:{}", STANDARD_NO_PAD.encode(Sha256::digest(blob)))
    }

    #[test]
    fn endpoints() {
        assert!(Endpoint::new("10.232.2.12", 22, "root").is_ok());
        assert!(Endpoint::new("app-dev.example.com", 2222, "orbit").is_ok());
        assert!(Endpoint::new("::1", 22, "root").is_ok());
        for (host, port, user) in [
            ("", 22, "root"),
            ("-oProxyCommand=x", 22, "root"),
            ("a b", 22, "root"),
            ("h", 0, "root"),
            ("h", 22, ""),
            ("h", 22, "ro ot"),
            ("h", 22, "-l"),
        ] {
            assert!(
                Endpoint::new(host, port, user).is_err(),
                "{host:?} {port} {user:?}"
            );
        }
    }

    #[test]
    fn host_key_must_match_its_pin() {
        let pin = fingerprint(KEY);
        assert!(valid_fingerprint(&pin));
        assert!(HostKey::approved(KEY, &pin).is_ok());
        let other = format!("SHA256:{}", STANDARD_NO_PAD.encode([0u8; 32]));
        assert!(
            HostKey::approved(KEY, &other)
                .unwrap_err()
                .contains("does not match")
        );
        assert!(HostKey::approved("ssh-dss AAAA", &pin).is_err());
        assert!(HostKey::approved(&format!("{KEY} extra"), &pin).is_err());
        // A blob that names another algorithm than its line.
        let rsa = KEY.replacen("ssh-ed25519", "ssh-rsa", 1);
        assert!(HostKey::approved(&rsa, &pin).is_err());
    }

    #[test]
    fn fingerprint_shape() {
        assert!(!valid_fingerprint("SHA256:abc"));
        assert!(!valid_fingerprint("MD5:aa:bb"));
        assert!(!valid_fingerprint(""));
    }

    #[tokio::test]
    async fn session_sends_each_payload_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("payload");
        std::fs::write(&file, b"0123456789").unwrap();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            "echo orbit:send-secret; head -c 6 > /dev/null; echo orbit:send-file; head -c 10 | sha256sum",
        ]);
        let sends = [
            ("orbit:send-file", Payload::File(&file)),
            ("orbit:send-secret", Payload::Bytes(b"s3cret")),
        ];
        let out = session(command, &sends, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap();
        let digest = format!("{:x}", Sha256::digest(b"0123456789"));
        assert!(out.contains(&digest), "{out}");
        assert!(
            !out.contains("s3cret"),
            "a payload never reaches the output"
        );
    }

    #[tokio::test]
    async fn session_drains_a_noisy_stderr_and_kills_its_group() {
        // 1 MiB of stderr would block a child whose stderr is no longer read.
        let mut command = Command::new("sh");
        command.args(["-c", "head -c 1048576 /dev/zero >&2; echo done"]);
        let out = session(command, &[], Instant::now() + Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(out, "done\n");

        // At the deadline the grandchild that holds the pipes goes with the child.
        let pid_file = tempfile::NamedTempFile::new().unwrap();
        let path = pid_file.path().to_owned();
        let mut command = Command::new("sh");
        command.args([
            "-c",
            &format!("sleep 60 & echo $! > {}; wait", path.display()),
        ]);
        let started = std::time::Instant::now();
        let err = session(command, &[], Instant::now() + Duration::from_millis(300))
            .await
            .unwrap_err();
        assert_eq!(err, "timed out");
        assert!(started.elapsed() < Duration::from_secs(5));
        let pid: libc::pid_t = std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: signal 0 only checks that the process exists.
            let alive = unsafe { libc::kill(pid, 0) };
            alive != 0
        });
        assert!(gone, "the grandchild outlived the session");
    }

    #[tokio::test]
    async fn session_reports_stderr_and_times_out() {
        let mut command = Command::new("sh");
        command.args(["-c", "echo boom >&2; exit 3"]);
        let err = session(command, &[], Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err, "exit 3: boom");

        let mut command = Command::new("sh");
        command.args([
            "-c",
            "printf '%s\\n' '-----BEGIN PRIVATE KEY-----' 'L1_SECRET' 'L2_SECRET' 'L3_SECRET' 'L4_SECRET' 'L5_SECRET' 'L6_SECRET' '-----END PRIVATE KEY-----' >&2; printf '\\033[31mghp_0123456789abcdefghijABCDEFGHIJ\\033[0m denied\\n' >&2; exit 2",
        ]);
        let err = session(command, &[], Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(!err.contains("_SECRET"), "{err}");
        assert!(!err.contains("ghp_"), "{err}");
        assert!(err.contains("[REDACTED]"), "{err}");
        assert!(err.contains("denied"), "{err}");

        let command =
            BoundedCommand::from_argv(&["sleep", "20"], Duration::from_millis(100)).expect("argv");
        let err = bounded(command, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err, "timed out");

        let command = BoundedCommand::from_argv(
            &["sh", "-c", "echo nope >&2; exit 4"],
            Duration::from_secs(5),
        )
        .expect("argv");
        let err = bounded(command, Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(err, "exit 4: nope");

        let mut command = Command::new("sh");
        command.args(["-c", "echo orbit:send-agent"]);
        let err = session(command, &[], Instant::now() + Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.contains("does not hold"), "{err}");

        let mut command = Command::new("sh");
        command.args([
            "-c",
            "echo orbit:send-x; echo orbit:send-x; cat > /dev/null",
        ]);
        let err = session(
            command,
            &[("orbit:send-x", Payload::Bytes(b"1"))],
            Instant::now() + Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(err.contains("asked twice"), "{err}");
    }
}
