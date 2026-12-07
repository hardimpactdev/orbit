//! node:add's SSH step: one short session that gives the node its login user and starts orbit-agent. The agent does
//! every later setup step (`node.setup`).
//!
//! The rules come from Orbit's node add: the login user `orbit` with a bash shell and a home, the sudo rule
//! `/etc/sudoers.d/<prefix>-<user>` with `<user> ALL=(ALL) NOPASSWD: ALL` checked by `visudo -cf`
//! (`NativeNodeEnrollmentInput`), the bootstrap user `root` and sudo only for another user (`NodeEnrollmentPolicy`,
//! `operation-node-add.yml`), and the agent unit as root with `Restart=always` and `RestartSec=2`
//! (`NodeAgentSshExecutor`). The agent runs from its own folder `/opt/<prefix>-agent/current/bin`, as Orbit keeps
//! `/opt/orbit-agent` apart from `/opt/orbit-runtime`.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::Instant;

use crate::ssh::{self, Endpoint, Identity, Payload};

/// The login user node:add creates by default, or reuses on a node shared with another Orbit.
pub const LOGIN_USER: &str = "orbit";

/// The last line of a bootstrap that finished.
const DONE: &str = "orbit:done";

/// The line that asks for the agent binary, when the node has none.
const SEND_AGENT: &str = "orbit:send-agent";

/// The line that asks for the node's NATS nkey seed.
const SEND_CREDENTIALS: &str = "orbit:send-credentials";

/// How long the SSH step may take, the agent copy included.
const BUDGET: Duration = Duration::from_secs(5 * 60);

/// What node:add needs to reach a node. Stored as the Operation's input, so a Gateway restart resumes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    /// The name of a key in the Gateway's key folder.
    pub ssh_key: String,
    pub ssh_host_fingerprint: String,
    /// The user that gets the Gateway's key and passwordless sudo: `orbit`, or the running Orbit's login user on a
    /// shared node.
    pub login_user: String,
    /// The ports the node's Caddy serves on (`ORBIT_HTTP_PORT`, `ORBIT_HTTPS_PORT`).
    pub http_port: u16,
    pub https_port: u16,
    /// Whether `node.setup` closes root SSH login. False on a node shared with the running Orbit, which may still reach
    /// the node as root.
    pub harden_ssh: bool,
    /// The HTTP proxy the node's Instance containers reach the internet through (`ORBIT_INSTANCE_PROXY`), such as
    /// `http://10.253.0.1:3128`. Orbit's containers have no DNS and use the node's egress proxy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_proxy: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Brings a node's agent up. The Gateway uses [`SshBootstrap`]; tests use a stand-in.
pub trait Bootstrap: Send + Sync {
    /// Runs the SSH step and answers what it did. `nats_seed` is the node's NATS nkey seed: a secret that only the
    /// session's stdin carries.
    fn run<'a>(
        &'a self,
        target: &'a Target,
        nats_seed: &'a str,
    ) -> BoxFuture<'a, Result<Value, String>>;

    /// The public key the login user gets: `node.setup` checks it is still there before it closes root login.
    fn login_key(&self) -> &str;
}

/// The settings the bootstrap writes into the node's agent config.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Names `/opt/<prefix>-agent`, `/etc/<prefix>`, `<prefix>-agent.service` and the sudo rule.
    pub prefix: String,
    /// The NATS URL agents connect to.
    pub agent_nats_url: String,
    pub subject_prefix: String,
    /// The folder of SSH keys a request may name.
    pub key_dir: PathBuf,
}

impl Settings {
    /// The agent's folder: `<version>/bin/orbit-agent` behind `current`, on the Gateway's host and on every node.
    pub fn agent_folder(&self) -> PathBuf {
        PathBuf::from(format!("/opt/{}-agent", self.prefix))
    }
}

/// Whether `name` can name a key in the key folder.
pub fn valid_key_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The Gateway's own SSH bootstrap.
pub struct SshBootstrap {
    settings: Settings,
    /// The Gateway's key (`<key_dir>/gateway`); the login user gets its public half.
    gateway: Identity,
}

impl SshBootstrap {
    pub async fn new(settings: Settings) -> Result<Self, String> {
        let gateway = Identity::load(&settings.key_dir.join("gateway")).await?;
        Ok(Self { settings, gateway })
    }

    async fn bootstrap(&self, target: &Target, nats_seed: &str) -> Result<Value, String> {
        let deadline = Instant::now() + BUDGET;
        let endpoint = Endpoint::new(&target.host, target.ssh_port, &target.ssh_user)?;
        let identity = if target.ssh_key == "gateway" {
            self.gateway.clone()
        } else {
            Identity::load(&self.settings.key_dir.join(&target.ssh_key)).await?
        };
        let agent = Agent::read(&self.settings.agent_folder()).await?;
        let host_key = ssh::scan(&endpoint, &target.ssh_host_fingerprint, deadline).await?;
        let script = script(&Script {
            settings: &self.settings,
            target,
            login_key: self.gateway.public_key(),
            agent: &agent,
            seed_len: nats_seed.len(),
        });
        let sends = [
            (SEND_CREDENTIALS, Payload::Bytes(nats_seed.as_bytes())),
            (SEND_AGENT, Payload::File(&agent.path)),
        ];
        let out = identity
            .run(
                &endpoint,
                &host_key,
                &command(&target.ssh_user, &script),
                &sends,
                deadline,
            )
            .await?;
        let lines: Vec<&str> = out.lines().collect();
        if lines.last() != Some(&DONE) {
            return Err(format!("the bootstrap stopped early: {}", out.trim()));
        }
        Ok(json!({
            "agent_copied": lines.contains(&SEND_AGENT),
            "agent_version": agent.version,
            "login_user": target.login_user,
        }))
    }
}

impl Bootstrap for SshBootstrap {
    fn run<'a>(
        &'a self,
        target: &'a Target,
        nats_seed: &'a str,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(self.bootstrap(target, nats_seed))
    }

    fn login_key(&self) -> &str {
        self.gateway.public_key()
    }
}

/// The agent binary in the Gateway's agent folder: `<folder>/<version>/bin/orbit-agent` behind `current`.
#[derive(Debug)]
pub struct Agent {
    pub path: PathBuf,
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

impl Agent {
    pub async fn read(folder: &Path) -> Result<Self, String> {
        let link = folder.join("current/bin/orbit-agent");
        let path = tokio::fs::canonicalize(&link)
            .await
            .map_err(|e| format!("{}: {e}", link.display()))?;
        let version = path
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|v| v.to_str())
            .filter(|v| {
                !v.starts_with('.')
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            })
            .ok_or_else(|| {
                format!(
                    "{} is not <agent folder>/<version>/bin/orbit-agent",
                    path.display()
                )
            })?
            .to_string();
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(&bytes)),
            path,
            version,
        })
    }
}

/// Quotes `s` for a POSIX shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The remote command: the script in `sh -c`, through `sudo -n` when the user is not root.
pub fn command(ssh_user: &str, script: &str) -> String {
    let run = format!("sh -c {}", quote(script));
    if ssh_user == "root" {
        run
    } else {
        format!("sudo -n {run}")
    }
}

pub struct Script<'a> {
    pub settings: &'a Settings,
    pub target: &'a Target,
    pub login_key: &'a str,
    pub agent: &'a Agent,
    /// The length of the NATS seed the session sends on stdin.
    pub seed_len: usize,
}

/// The bootstrap script. Every step is idempotent, so a repeat or a resumed node:add is safe. It holds no secret: the
/// NATS seed and the agent binary arrive on stdin when it asks for them.
pub fn script(s: &Script) -> String {
    let p = &s.settings.prefix;
    let mut env = format!(
        "ORBIT_NATS_URL={}\nORBIT_NODE={}\nORBIT_SUBJECT_PREFIX={}\nORBIT_NATS_CREDENTIALS=/etc/{p}/nats.nkey\nORBIT_NAME_PREFIX={p}\nORBIT_AGENT_UNIT={p}-agent.service\nORBIT_HTTP_PORT={}\nORBIT_HTTPS_PORT={}",
        s.settings.agent_nats_url,
        s.target.name,
        s.settings.subject_prefix,
        s.target.http_port,
        s.target.https_port,
    );
    if let Some(proxy) = &s.target.instance_proxy {
        env.push_str(&format!("\nORBIT_INSTANCE_PROXY={proxy}"));
    }
    let unit = format!(
        "# Managed by Orbit (node:add).
[Unit]
Description=Orbit node agent
Wants=network-online.target
After=network-online.target

[Service]
Type=simple
User=root
Group=root
EnvironmentFile=/etc/{p}/agent.env
ExecStart=/opt/{p}-agent/current/bin/orbit-agent
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target"
    );
    format!(
        r#"set -eu
umask 022
p={p}
u={user}
key={key}
ver={ver}
changed=0
# put PATH MODE CONTENT: write CONTENT (plus a newline) when it differs; true when it wrote.
put() {{
  if [ -f "$1" ] && [ "$(cat "$1")" = "$3" ]; then chmod "$2" "$1"; return 1; fi
  tmp=$(mktemp "$1.XXXXXX")
  printf '%s\n' "$3" > "$tmp"
  chmod "$2" "$tmp"
  mv -f "$tmp" "$1"
}}

# The login user, reused when it exists.
id -u "$u" >/dev/null 2>&1 || useradd --create-home --home-dir "/home/$u" --shell /bin/bash "$u"
home=$(getent passwd "$u" | cut -d: -f6)
group=$(id -gn "$u")
install -d -m 0700 -o "$u" -g "$group" "$home/.ssh"
keys="$home/.ssh/authorized_keys"
[ -f "$keys" ] || install -m 0600 -o "$u" -g "$group" /dev/null "$keys"
grep -qxF "$key" "$keys" || printf '%s\n' "$key" >> "$keys"
chown "$u:$group" "$keys"
chmod 0600 "$keys"

# Its sudo rule, checked by visudo before it goes live.
rule="/etc/sudoers.d/$p-$u"
want="$u ALL=(ALL) NOPASSWD: ALL"
if ! [ -f "$rule" ] || [ "$(cat "$rule")" != "$want" ]; then
  tmp=$(mktemp)
  printf '%s\n' "$want" > "$tmp"
  if ! visudo -cf "$tmp" >/dev/null; then rm -f "$tmp"; echo 'visudo rejected the sudo rule' >&2; exit 1; fi
  install -m 0440 -o root -g root "$tmp" "$rule"
  rm -f "$tmp"
fi

# The node's NATS credentials, from the Gateway on stdin. node.add issues a new key on every run.
install -d -m 0755 "/etc/$p"
creds="/etc/$p/nats.nkey"
tmp=$(mktemp "$creds.XXXXXX")
echo {send_credentials}
head -c {seed_len} > "$tmp"
if [ "$(wc -c < "$tmp")" -ne {seed_len} ]; then rm -f "$tmp"; echo 'the NATS credentials arrived short' >&2; exit 1; fi
if cmp -s "$tmp" "$creds"; then rm -f "$tmp"; else chmod 0600 "$tmp"; mv -f "$tmp" "$creds"; changed=1; fi

# The agent in its own folder. A container has it mounted; a node without it gets the Gateway's copy.
ag="/opt/$p-agent"
if ! [ -x "$ag/current/bin/orbit-agent" ]; then
  install -d -m 0755 "$ag/$ver/bin"
  tmp=$(mktemp "$ag/$ver/bin/.orbit-agent.XXXXXX")
  echo {send}
  head -c {size} > "$tmp"
  if [ "$(sha256sum < "$tmp" | cut -d' ' -f1)" != {sha} ]; then rm -f "$tmp"; echo 'the agent binary arrived damaged' >&2; exit 1; fi
  chmod 0755 "$tmp"
  mv -f "$tmp" "$ag/$ver/bin/orbit-agent"
  ln -sfn "$ver" "$ag/.current.new"
  mv -T "$ag/.current.new" "$ag/current"
  changed=1
fi

# Its config and unit, then start it. A change restarts it.
if put "/etc/$p/agent.env" 0600 {env}; then changed=1; fi
if put "/etc/systemd/system/$p-agent.service" 0644 {unit}; then changed=1; systemctl daemon-reload; fi
systemctl enable -q "$p-agent.service"
if [ "$changed" = 1 ]; then systemctl restart "$p-agent.service"; else systemctl start "$p-agent.service"; fi
systemctl is-active -q "$p-agent.service"
echo {done}
"#,
        user = s.target.login_user,
        key = quote(s.login_key),
        ver = quote(&s.agent.version),
        send = SEND_AGENT,
        send_credentials = SEND_CREDENTIALS,
        seed_len = s.seed_len,
        size = s.agent.size,
        sha = quote(&s.agent.sha256),
        env = quote(&env),
        unit = quote(&unit),
        done = DONE,
    )
}

/// A stand-in for the SSH step in tests.
#[cfg(test)]
pub mod testing {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Records each target and answers `outcome` (success when `None`), after `gate` opens when one is set.
    #[derive(Default)]
    pub struct FakeBootstrap {
        pub targets: Mutex<Vec<Target>>,
        pub seeds: Mutex<Vec<String>>,
        pub outcome: Option<String>,
        pub gate: Option<Arc<tokio::sync::Notify>>,
    }

    impl Bootstrap for FakeBootstrap {
        fn run<'a>(
            &'a self,
            target: &'a Target,
            nats_seed: &'a str,
        ) -> BoxFuture<'a, Result<Value, String>> {
            Box::pin(async move {
                self.targets.lock().unwrap().push(target.clone());
                self.seeds.lock().unwrap().push(nats_seed.to_owned());
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                }
                match &self.outcome {
                    Some(error) => Err(error.clone()),
                    None => Ok(json!({"agent_copied": false})),
                }
            })
        }

        fn login_key(&self) -> &str {
            "ssh-ed25519 AAAA"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            prefix: "orbit-omega".into(),
            agent_nats_url: "nats://10.232.2.11:4222".into(),
            subject_prefix: "omega".into(),
            key_dir: "/etc/orbit/ssh".into(),
        }
    }

    fn agent() -> Agent {
        Agent {
            path: "/opt/orbit-omega-agent/abc/bin/orbit-agent".into(),
            version: "abc".into(),
            size: 42,
            sha256: "00".repeat(32),
        }
    }

    fn target() -> Target {
        Target {
            name: "app-dev".into(),
            host: "10.232.2.12".into(),
            ssh_port: 22,
            ssh_user: "root".into(),
            ssh_key: "gateway".into(),
            ssh_host_fingerprint: "SHA256:x".into(),
            login_user: "orbit".into(),
            http_port: 8080,
            https_port: 8443,
            harden_ssh: true,
            instance_proxy: None,
            roles: vec![],
        }
    }

    fn render() -> String {
        render_for(&target())
    }

    fn render_for(target: &Target) -> String {
        script(&Script {
            settings: &settings(),
            target,
            login_key: "ssh-ed25519 AAAA",
            agent: &agent(),
            seed_len: 58,
        })
    }

    #[test]
    fn quotes_for_the_shell() {
        assert_eq!(quote("a b"), "'a b'");
        assert_eq!(quote("it's"), r"'it'\''s'");
        let out = std::process::Command::new("sh")
            .args(["-c", &format!("printf %s {}", quote("$(x) 'y' `z`"))])
            .output()
            .unwrap();
        assert_eq!(out.stdout, b"$(x) 'y' `z`");
    }

    #[test]
    fn root_runs_the_script_and_others_use_sudo() {
        assert_eq!(command("root", "echo hi"), "sh -c 'echo hi'");
        assert_eq!(command("ubuntu", "echo hi"), "sudo -n sh -c 'echo hi'");
    }

    #[test]
    fn script_follows_orbits_node_add() {
        let s = render();
        assert!(s.contains("u=orbit\n"));
        assert!(s.contains(r#"want="$u ALL=(ALL) NOPASSWD: ALL""#));
        assert!(s.contains(r#"rule="/etc/sudoers.d/$p-$u""#));
        assert!(s.contains("visudo -cf"));
        assert!(s.contains("--shell /bin/bash"));
        assert!(s.contains("User=root\nGroup=root\n"));
        assert!(s.contains("Restart=always\nRestartSec=2\n"));
        assert!(s.contains("ExecStart=/opt/orbit-omega-agent/current/bin/orbit-agent"));
        assert!(s.contains(r#"ag="/opt/$p-agent""#));
        assert!(!s.contains("-runtime"));
        assert!(s.contains("EnvironmentFile=/etc/orbit-omega/agent.env"));
        assert!(s.contains(
            "ORBIT_NATS_URL=nats://10.232.2.11:4222\nORBIT_NODE=app-dev\nORBIT_SUBJECT_PREFIX=omega\nORBIT_NATS_CREDENTIALS=/etc/orbit-omega/nats.nkey\nORBIT_NAME_PREFIX=orbit-omega\nORBIT_AGENT_UNIT=orbit-omega-agent.service\nORBIT_HTTP_PORT=8080\nORBIT_HTTPS_PORT=8443'"
        ));
        assert!(!s.contains("ORBIT_INSTANCE_PROXY"));
        assert!(s.contains("head -c 42 "));
        // The seed arrives on stdin, owned by root and mode 0600, and replaces the old one only when it differs.
        assert!(s.contains("echo orbit:send-credentials\nhead -c 58 > \"$tmp\""));
        assert!(s.contains(r#"creds="/etc/$p/nats.nkey""#));
        assert!(s.contains(r#"chmod 0600 "$tmp"; mv -f "$tmp" "$creds""#));
        assert!(s.ends_with("echo orbit:done\n"));
        // Root login stays: closing it is the agent's node.setup.
        assert!(!s.contains("PermitRootLogin"));
    }

    #[test]
    fn the_instance_proxy_goes_into_the_agent_config() {
        let mut t = target();
        t.instance_proxy = Some("http://10.253.0.1:3128".into());
        assert!(
            render_for(&t)
                .contains("ORBIT_HTTPS_PORT=8443\nORBIT_INSTANCE_PROXY=http://10.253.0.1:3128'")
        );
    }

    #[test]
    fn script_is_valid_sh() {
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", &render()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn key_names() {
        assert!(valid_key_name("gateway"));
        assert!(valid_key_name("fleet-key.v2"));
        for bad in ["", "../x", ".hidden", "a/b", &"k".repeat(65)] {
            assert!(!valid_key_name(bad), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn agent_is_read_from_the_agent_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("v1/bin")).unwrap();
        std::fs::write(dir.path().join("v1/bin/orbit-agent"), b"bin").unwrap();
        std::os::unix::fs::symlink("v1", dir.path().join("current")).unwrap();
        let agent = Agent::read(dir.path()).await.unwrap();
        assert_eq!(agent.version, "v1");
        assert_eq!(agent.size, 3);
        assert_eq!(agent.sha256, format!("{:x}", Sha256::digest(b"bin")));
        assert!(Agent::read(&dir.path().join("missing")).await.is_err());
    }
}
