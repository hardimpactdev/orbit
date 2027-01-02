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

use crate::node_id::NodeId;
use crate::ssh::{self, Endpoint, Identity, Payload};

/// The login user node:add creates by default, or reuses on a node shared with another Orbit.
pub const LOGIN_USER: &str = "orbit";

/// The last line of a bootstrap that finished.
const DONE: &str = "orbit:done";

/// The line that asks for the agent binary, when the node has none.
const SEND_AGENT: &str = "orbit:send-agent";

/// The line that asks for the node's NATS nkey seed.
const SEND_CREDENTIALS: &str = "orbit:send-credentials";
const SEND_WIREGUARD: &str = "orbit:send-wireguard";
const WIREGUARD_PUBLIC_KEY: &str = "orbit:wireguard-public-key ";
const CLOCK_STATUS: &str = "orbit:clock ";

/// Maximum acceptable host clock skew in seconds before SSH bootstrap refuses provisioning.
pub const MAX_BOOTSTRAP_SKEW_SECS: i64 = 15;

/// How long the SSH step may take, the agent copy included.
const BUDGET: Duration = Duration::from_secs(5 * 60);

/// What node:add needs to reach a node. Stored as the Operation's input, so a Hub restart resumes it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    pub host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    /// The name of a key in the Hub's key folder.
    pub ssh_key: String,
    pub ssh_host_fingerprint: String,
    /// The user that gets the Hub's key and passwordless sudo: `orbit`, or the running Orbit's login user on a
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
    /// Per-node role settings persisted on the node in `/var/lib/<prefix>/agent/role-settings.json`.
    #[serde(default, skip_serializing_if = "orbit_proto::RoleSettings::is_empty")]
    pub settings: orbit_proto::RoleSettings,
    #[serde(default)]
    pub roles: Vec<String>,
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Brings a node's agent up. The Hub uses [`SshBootstrap`]; tests use a stand-in.
pub trait Bootstrap: Send + Sync {
    /// Runs the SSH step and answers what it did. `nats_seed` is the node's NATS nkey seed: a secret that only the
    /// session's stdin carries.
    fn run<'a>(
        &'a self,
        target: &'a Target,
        nats_seed: &'a str,
        wireguard_peer: Option<&'a Value>,
        agent: Option<&'a Agent>,
    ) -> BoxFuture<'a, Result<Value, String>>;

    /// The public key the login user gets: `node.setup` checks it is still there before it closes root login.
    fn login_key(&self) -> &str;
}

/// The settings the bootstrap writes into the node's agent config.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Names `/opt/<prefix>-agent`, `/etc/<prefix>`, `<prefix>-agent.service` and the sudo rule.
    pub prefix: String,
    /// Optional WireGuard interface override passed into `agent.env` (`ORBIT_WIREGUARD_INTERFACE`)
    /// so coexistence nodes (`ORBIT_NAME_PREFIX=orbit-alt`) share the existing `orbit` WireGuard mesh.
    pub wireguard_interface: Option<String>,
    /// The NATS URL agents connect to.
    pub agent_nats_url: String,
    /// The Hub's HTTP origin (`ORBIT_HUB_URL`), when it is configured.
    pub hub_url: Option<String>,
    /// Hub transport ports used before a node receives its first configuration order.
    pub firewall_ports: orbit_proto::firewall::TransportPorts,
    pub subject_prefix: String,
    /// The folder of SSH keys a request may name.
    pub key_dir: PathBuf,
}

impl Settings {
    /// The agent's folder: `<version>/bin/orbit-agent` behind `current`, on the Hub's host and on every node.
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

/// The Hub's own key in the key folder, and in a request's `ssh_key`.
const HUB_KEY: &str = "hub";

/// The Hub's own SSH bootstrap.
pub struct SshBootstrap {
    settings: Settings,
    /// [`HUB_KEY`] in `key_dir`; the login user gets its public half.
    hub: Identity,
}

impl SshBootstrap {
    pub async fn new(settings: Settings) -> Result<Self, String> {
        let hub = Identity::load(&settings.key_dir.join(HUB_KEY)).await?;
        Ok(Self { settings, hub })
    }

    async fn bootstrap(
        &self,
        target: &Target,
        nats_seed: &str,
        wireguard_peer: Option<&Value>,
        agent: Option<&Agent>,
    ) -> Result<Value, String> {
        let deadline = Instant::now() + BUDGET;
        let endpoint = Endpoint::new(&target.host, target.ssh_port, &target.ssh_user)?;
        let identity = if target.ssh_key == HUB_KEY {
            self.hub.clone()
        } else {
            Identity::load(&self.settings.key_dir.join(&target.ssh_key)).await?
        };
        let local_agent;
        let agent = match agent {
            Some(agent) => agent,
            None => {
                local_agent = Agent::read(&self.settings.agent_folder()).await?;
                &local_agent
            }
        };
        let wg_bytes = wireguard_peer
            .map(serde_json::to_vec)
            .transpose()
            .map_err(|error| format!("encode WireGuard peer input: {error}"))?;
        let hub_public_key = crate::db::hub_key::public_key()
            .await
            .map_err(|error| format!("read the Hub's signing key: {error}"))?;
        let node_id = crate::db::node_ids::require(&target.name)
            .await
            .map_err(|error| format!("read the node's identity: {error}"))?;
        let host_key = ssh::scan(&endpoint, &target.ssh_host_fingerprint, deadline).await?;
        let script = script(&Script {
            settings: &self.settings,
            target,
            node_id,
            login_key: self.hub.public_key(),
            agent,
            seed_len: nats_seed.len(),
            wireguard_len: wg_bytes.as_ref().map(Vec::len),
            hub_epoch: chrono::Utc::now().timestamp(),
            hub_public_key: &hub_public_key,
        });
        let mut sends = vec![
            (SEND_CREDENTIALS, Payload::Bytes(nats_seed.as_bytes())),
            (SEND_AGENT, Payload::File(&agent.path)),
        ];
        if let Some(bytes) = &wg_bytes {
            sends.push((SEND_WIREGUARD, Payload::Bytes(bytes)));
        }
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
        let mut result = json!({
            "agent_copied": lines.contains(&SEND_AGENT),
            "agent_version": agent.version,
            "login_user": target.login_user,
        });
        if wireguard_peer.is_some() {
            result["wireguard_public_key"] = json!(wireguard_public_key(&lines)?);
        }
        if let Some(clock) = clock_status(&lines) {
            result["clock"] = clock;
        }
        Ok(result)
    }
}

fn clock_status(lines: &[&str]) -> Option<Value> {
    let raw = lines
        .iter()
        .rev()
        .find_map(|line| line.strip_prefix(CLOCK_STATUS))?;
    let mut skew: Option<i64> = None;
    let mut synchronized: Option<Value> = None;
    let mut service: Option<&str> = None;
    for token in raw.split_whitespace() {
        if let Some(v) = token.strip_prefix("skew=") {
            skew = v.parse::<i64>().ok();
        } else if let Some(v) = token.strip_prefix("synchronized=") {
            synchronized = Some(match v {
                "yes" => json!(true),
                "no" => json!(false),
                _ => Value::Null,
            });
        } else if let Some(v) = token.strip_prefix("service=") {
            service = Some(v);
        }
    }
    Some(json!({
        "skew_seconds": skew,
        "synchronized": synchronized.unwrap_or(Value::Null),
        "service": service,
    }))
}

fn wireguard_public_key<'a>(lines: &[&'a str]) -> Result<&'a str, String> {
    let mut keys = lines
        .iter()
        .filter_map(|line| line.strip_prefix(WIREGUARD_PUBLIC_KEY));
    let key = keys
        .next()
        .ok_or("WireGuard bootstrap did not report a public key")?;
    if keys.next().is_some() || !crate::api::canonical_wireguard_key(key) {
        return Err("WireGuard bootstrap reported an invalid or ambiguous public key".into());
    }
    Ok(key)
}

impl Bootstrap for SshBootstrap {
    fn run<'a>(
        &'a self,
        target: &'a Target,
        nats_seed: &'a str,
        wireguard_peer: Option<&'a Value>,
        agent: Option<&'a Agent>,
    ) -> BoxFuture<'a, Result<Value, String>> {
        Box::pin(self.bootstrap(target, nats_seed, wireguard_peer, agent))
    }

    fn login_key(&self) -> &str {
        self.hub.public_key()
    }
}

/// The agent binary the Hub sends over SSH.
#[derive(Debug)]
pub struct Agent {
    pub path: PathBuf,
    pub version: String,
    pub size: u64,
    pub sha256: String,
}

/// A verified agent binary and its managed release pin, when available.
#[derive(Debug)]
pub struct ResolvedAgent {
    pub agent: Agent,
    pub commit: Option<String>,
    pub tarball_sha256: Option<String>,
    pub release_url: Option<String>,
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
    /// The node's identity, which it connects to NATS as.
    pub node_id: NodeId,
    pub login_key: &'a str,
    pub agent: &'a Agent,
    /// The length of the NATS seed the session sends on stdin.
    pub seed_len: usize,
    /// The length of the WireGuard peer JSON, when this node needs a tunnel.
    pub wireguard_len: Option<usize>,
    /// Hub UTC Unix timestamp at SSH bootstrap start, used for the read-only host clock check.
    pub hub_epoch: i64,
    /// The Hub's ed25519 public key, which the node pins.
    pub hub_public_key: &'a str,
}

/// POSIX shell helpers ported from `apps/agent/src/commands/node_bootstrap.rs` and `os_release.rs`
/// (the Rust migration branch):
/// - `check_ubuntu`: strict `/etc/os-release` check for Ubuntu (`resolute`) without executing its content;
/// - `check_account_identity`: refuses `uid == 0`, relative homes, and `/`;
/// - `real_dir` / `opt_real_dir` / `opt_real_file`: refuses symlinks and wrong file types;
/// - `check_identity`: refuses a host whose agent stored another node's identity;
/// - `append_key`: reads and appends to `authorized_keys` with kernel `O_NOFOLLOW` (`dd iflag/oflag=nofollow`).
const BOOTSTRAP_GUARDS: &str = r#"os_val() {
  v="$1"
  case "$v" in
    \"*\") v=${v#\"}; v=${v%\"} ;;
    \'*\') v=${v#\'}; v=${v%\'} ;;
  esac
  case "$v" in
    ""|*[!A-Za-z0-9._-]*) return 1 ;;
  esac
  printf '%s' "$v"
}
check_ubuntu() {
  os_file="${1:-/etc/os-release}"
  os_id="" os_id_n=0 os_code="" os_code_n=0
  if ! [ -r "$os_file" ]; then
    echo "node.bootstrap_os_unsupported: Node operating system [unknown/unknown] is not supported." >&2
    exit 1
  fi
  while IFS= read -r line || [ -n "$line" ]; do
    case "$line" in
      ID=*)
        os_id_n=$((os_id_n + 1))
        os_id=${line#ID=}
        ;;
      VERSION_CODENAME=*)
        os_code_n=$((os_code_n + 1))
        os_code=${line#VERSION_CODENAME=}
        ;;
    esac
  done < "$os_file"
  if [ "$os_id_n" -ne 1 ] || [ "$os_code_n" -ne 1 ] \
    || ! os_id=$(os_val "$os_id") \
    || ! os_code=$(os_val "$os_code"); then
    echo "node.bootstrap_os_unsupported: Node operating system [unknown/unknown] is not supported." >&2
    exit 1
  fi
  if [ "$os_id" != "ubuntu" ] || [ "$os_code" != "resolute" ]; then
    echo "node.bootstrap_os_unsupported: Node operating system [$os_id/$os_code] is not supported." >&2
    exit 1
  fi
}
probe_clock() {
  clock_synced="unknown"
  clock_svc="unknown"
  if command -v systemctl >/dev/null 2>&1; then
    if systemctl is-active -q chrony.service 2>/dev/null; then
      clock_svc="chrony"
      if command -v chronyc >/dev/null 2>&1; then
        tr=$(chronyc -n -c tracking 2>/dev/null || true)
        if [ -n "$tr" ]; then
          st=$(printf '%s\n' "$tr" | head -n 1 | cut -d, -f3)
          lp=$(printf '%s\n' "$tr" | head -n 1 | cut -d, -f14)
          case "$st" in
            ""|*[!0-9]*) ;;
            *)
              if [ "$st" -ge 1 ] && [ "$st" -le 15 ] && [ "$lp" != "Not synchronised" ] && [ "$lp" != "Not synchronized" ]; then
                clock_synced="yes"
              else
                clock_synced="no"
              fi
              ;;
          esac
        fi
      fi
    elif systemctl is-active -q systemd-timesyncd.service 2>/dev/null; then
      clock_svc="systemd-timesyncd"
    elif systemctl is-active -q ntpd.service 2>/dev/null; then
      clock_svc="ntpd"
    elif systemctl is-active -q ntpsec.service 2>/dev/null; then
      clock_svc="ntpsec"
    elif systemctl is-active -q openntpd.service 2>/dev/null; then
      clock_svc="openntpd"
    elif command -v systemd-detect-virt >/dev/null 2>&1 && systemd-detect-virt -c >/dev/null 2>&1; then
      clock_svc="host"
    else
      clock_svc="none"
    fi
  elif command -v systemd-detect-virt >/dev/null 2>&1 && systemd-detect-virt -c >/dev/null 2>&1; then
    clock_svc="host"
  fi
  if [ "$clock_synced" = "unknown" ] && command -v timedatectl >/dev/null 2>&1; then
    td=$(timedatectl show -p NTPSynchronized --value 2>/dev/null || true)
    case "$td" in
      yes|no) clock_synced="$td" ;;
    esac
  fi
}
check_clock() {
  gw_epoch="$1"
  max_skew="$2"
  if [ -n "${ORBIT_TEST_CLOCK_EPOCH:-}" ]; then
    node_epoch="$ORBIT_TEST_CLOCK_EPOCH"
  else
    node_epoch=$(date -u +%s)
  fi
  skew=$((node_epoch - gw_epoch))
  [ "$skew" -lt 0 ] && skew=$((-skew))
  probe_clock
  if [ "$skew" -gt "$max_skew" ]; then
    echo "node.bootstrap_clock_skew: Node clock differs from Hub by ${skew}s (max ${max_skew}s, synchronized=${clock_synced}, service=${clock_svc}). Establish trustworthy NTP sync on the host before enrolling with Orbit; Orbit will not modify host time services or step the system clock." >&2
    exit 1
  fi
  printf '%s%s\n' 'orbit:clock ' "skew=${skew} synchronized=${clock_synced} service=${clock_svc}"
}
check_account_identity() {
  if [ "$2" -eq 0 ]; then
    echo "node.bootstrap_failed: login user $1 has uid 0" >&2
    exit 1
  fi
  case "$3" in
    ""|"/"|[!/]*)
      echo "node.bootstrap_failed: login user $1 has unsafe home $3" >&2
      exit 1
      ;;
  esac
}
real_dir() {
  if [ -L "$1" ] || ! [ -d "$1" ]; then echo "node.bootstrap_unsafe: $1 is not a real directory" >&2; exit 1; fi
}
opt_real_dir() {
  if [ -L "$1" ] || { [ -e "$1" ] && ! [ -d "$1" ]; }; then echo "node.bootstrap_unsafe: $1 is not a real directory" >&2; exit 1; fi
}
opt_real_file() {
  if [ -L "$1" ] || { [ -e "$1" ] && ! [ -f "$1" ]; }; then echo "node.bootstrap_unsafe: $1 is not a real file" >&2; exit 1; fi
}
check_identity() {
  opt_real_file "$1"
  if [ -f "$1" ] && [ "$(dd if="$1" iflag=nofollow status=none)" != "$2" ]; then
    echo "node.bootstrap_identity_conflict: $1 says that this host is another node; remove that node's agent and its folder first" >&2
    exit 1
  fi
}
create_key_file() {
  if ! [ -e "$1" ]; then
    (umask 077; dd if=/dev/null of="$1" conv=excl oflag=nofollow status=none)
  fi
}
append_key() {
  existing=$(dd if="$2" iflag=nofollow status=none)
  if ! printf '%s\n' "$existing" | grep -qxF "$1"; then
    if [ -s "$2" ] && [ "$(dd if="$2" iflag=nofollow status=none | tail -c 1 | wc -l)" -eq 0 ]; then
      printf '\n' | dd of="$2" oflag=append,nofollow conv=notrunc status=none
    fi
    printf '%s\n' "$1" | dd of="$2" oflag=append,nofollow conv=notrunc status=none
  fi
}"#;

/// The bootstrap script. Every step is idempotent, so a repeat or a resumed node:add is safe. It holds no secret: the
/// NATS seed, the agent binary and the WireGuard input arrive on stdin when it asks for them.
pub fn script(s: &Script) -> String {
    let p = &s.settings.prefix;
    let firewall_ports =
        serde_json::to_string(&s.settings.firewall_ports).expect("transport ports serialize");
    let mut env = format!(
        "ORBIT_FIREWALL_PORTS='{firewall_ports}'\nORBIT_NATS_URL={}\nORBIT_NODE={}\n{id_var}={}\nORBIT_SUBJECT_PREFIX={}\nORBIT_NATS_CREDENTIALS=/etc/{p}/nats.nkey\nORBIT_NAME_PREFIX={p}\nORBIT_AGENT_UNIT={p}-agent.service\n{key_var}={hub_key}",
        s.settings.agent_nats_url,
        s.target.name,
        s.node_id,
        s.settings.subject_prefix,
        id_var = orbit_proto::identity::NODE_ID_VAR,
        key_var = orbit_proto::bulk::HUB_KEY_VAR,
        hub_key = s.hub_public_key,
    );
    if let Some(url) = &s.settings.hub_url {
        env.push_str(&format!("\n{}={url}", orbit_proto::hub_url::VAR));
    }
    if let Some(iface) = &s.settings.wireguard_interface {
        env.push_str(&format!("\nORBIT_WIREGUARD_INTERFACE={iface}"));
    }
    if let Some(proxy) = &s.target.instance_proxy {
        env.push_str(&format!("\nORBIT_INSTANCE_PROXY={proxy}"));
    }
    let role_settings = serde_json::to_string(&s.target.settings).expect("RoleSettings serializes");
    let iface = s.settings.wireguard_interface.as_deref().unwrap_or(p);
    let wireguard = s.wireguard_len.map_or_else(String::new, |len| {
        format!(
            r#"
# Configure the tunnel before the agent tries to reach NATS.
(
  wg_tmp=$(mktemp)
  trap 'rm -f -- "$wg_tmp"' EXIT
  echo {SEND_WIREGUARD}
  head -c {len} | dd of="$wg_tmp" oflag=nofollow status=none
  if [ "$(wc -c < "$wg_tmp")" -ne {len} ]; then echo 'the WireGuard input arrived short' >&2; exit 1; fi
  reply=$(ORBIT_NAME_PREFIX="$p" "$ag/current/bin/orbit-agent" wireguard-bootstrap --interface {iface} < "$wg_tmp")
  pubkey=$(printf '%s\n' "$reply" | sed -n 's/.*"public_key":"\([^"]*\)".*/\1/p')
  printf '%s%s\n' '{WIREGUARD_PUBLIC_KEY}' "$pubkey"
)
"#,
            iface = quote(iface),
        )
    });
    let unit = format!(
        "# Managed by Orbit (node:add).
[Unit]
Description=Orbit node agent
Wants=network-online.target
After=network-online.target orbit-vpn@{iface}.service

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
{guards}
# put PATH MODE CONTENT: write CONTENT (plus a newline) with O_NOFOLLOW + atomic rename when it differs; true when it wrote.
put() {{
  opt_real_file "$1"
  if [ -f "$1" ] && [ "$(dd if="$1" iflag=nofollow status=none)" = "$3" ]; then chmod "$2" "$1"; return 1; fi
  tmp=$(mktemp "$1.XXXXXX")
  printf '%s\n' "$3" | dd of="$tmp" oflag=nofollow status=none
  chmod "$2" "$tmp"
  mv -f "$tmp" "$1"
}}

# Verify supported Ubuntu release and host clock before any host mutation.
check_ubuntu /etc/os-release
if [ "$(uname -m)" != "{machine}" ]; then echo 'Linux CPU architecture differs from enrollment' >&2; exit 1; fi
check_clock {hub_epoch} {max_skew}

# An agent stores who its node is once and for good. A host that still has another node's agent keeps it as it is, with its
# credentials and settings, until somebody removes that.
opt_real_dir "/var/lib/$p"
opt_real_dir "/var/lib/$p/agent"
check_identity "/var/lib/$p/agent/{id_file}" {node_id}

# The login user, reused when it exists. Refuse uid 0, unsafe homes and symlinks before writing.
id -u "$u" >/dev/null 2>&1 || useradd --create-home --home-dir "/home/$u" --shell /bin/bash "$u"
uid=$(id -u "$u")
home=$(getent passwd "$u" | cut -d: -f6)
group=$(id -gn "$u")
check_account_identity "$u" "$uid" "$home"
real_dir "$home"
opt_real_dir "$home/.ssh"
opt_real_dir "$home/.orbit"
keys="$home/.ssh/authorized_keys"
opt_real_file "$keys"
for d in "$home/.ssh" "$home/.orbit"; do
  [ -d "$d" ] || install -d -m 0700 -o "$u" -g "$group" "$d"
done
create_key_file "$keys"
append_key "$key" "$keys"
chown -h "$u:$group" "$keys"
chmod 0600 "$keys"

# Its sudo rule, checked by visudo before it goes live. When sudo is absent on a bare root host,
# node.setup installs sudo in its base packages and writes the validated rule.
rule="/etc/sudoers.d/$p-$u"
want="$u ALL=(ALL) NOPASSWD: ALL"
opt_real_dir /etc/sudoers.d
opt_real_file "$rule"
if command -v visudo >/dev/null 2>&1; then
  real_dir /etc/sudoers.d
  if ! [ -f "$rule" ] || [ "$(dd if="$rule" iflag=nofollow status=none)" != "$want" ]; then
    tmp=$(mktemp "/etc/sudoers.d/.$p-$u.XXXXXX")
    printf '%s\n' "$want" | dd of="$tmp" oflag=nofollow status=none
    chmod 0440 "$tmp"
    chown -h root:root "$tmp"
    if ! visudo -cf "$tmp" >/dev/null; then rm -f "$tmp"; echo 'visudo rejected the sudo rule' >&2; exit 1; fi
    mv -f "$tmp" "$rule"
  fi
fi

# The node's NATS credentials, from the Hub on stdin. node.add issues a new key on every run.
opt_real_dir "/etc/$p"
install -d -m 0755 "/etc/$p"
creds="/etc/$p/nats.nkey"
opt_real_file "$creds"
tmp=$(mktemp "$creds.XXXXXX")
echo {send_credentials}
head -c {seed_len} | dd of="$tmp" oflag=nofollow status=none
if [ "$(wc -c < "$tmp")" -ne {seed_len} ]; then rm -f "$tmp"; echo 'the NATS credentials arrived short' >&2; exit 1; fi
if [ -f "$creds" ] && cmp -s "$tmp" "$creds"; then rm -f "$tmp"; else chmod 0600 "$tmp"; mv -f "$tmp" "$creds"; changed=1; fi

# Keep a matching binary even when it is mounted read-only. Replace an absent or older binary.
ag="/opt/$p-agent"
if ! [ -x "$ag/current/bin/orbit-agent" ] || [ "$(sha256sum < "$ag/current/bin/orbit-agent" | cut -d' ' -f1)" != {sha} ]; then
  if [ -e "$ag" ] && ! [ -w "$ag" ]; then echo "the agent folder $ag is read-only and its binary differs" >&2; exit 1; fi
  install -d -m 0755 "$ag/$ver/bin"
  tmp=$(mktemp "$ag/$ver/bin/.orbit-agent.XXXXXX")
  echo {send}
  head -c {size} | dd of="$tmp" oflag=nofollow status=none
  if [ "$(sha256sum < "$tmp" | cut -d' ' -f1)" != {sha} ]; then rm -f "$tmp"; echo 'the agent binary arrived damaged' >&2; exit 1; fi
  chmod 0755 "$tmp"
  mv -f "$tmp" "$ag/$ver/bin/orbit-agent"
  ln -sfn "$ver" "$ag/.current.new"
  mv -T "$ag/.current.new" "$ag/current"
  changed=1
fi
{wireguard}
# Its role settings, config and unit, then start it. A change restarts it.
opt_real_dir "/var/lib/$p"
opt_real_dir "/var/lib/$p/agent"
install -d -m 0755 "/var/lib/$p/agent"
if put "/var/lib/$p/agent/role-settings.json" 0600 {role_settings}; then changed=1; fi
if put "/etc/$p/agent.env" 0600 {env}; then changed=1; fi
if put "/etc/systemd/system/$p-agent.service" 0644 {unit}; then changed=1; systemctl daemon-reload; fi
systemctl enable -q "$p-agent.service"
if [ "$changed" = 1 ]; then systemctl restart "$p-agent.service"; else systemctl start "$p-agent.service"; fi
systemctl is-active -q "$p-agent.service"
echo {done}
"#,
        guards = BOOTSTRAP_GUARDS,
        machine = s.target.settings.linux_arch().machine(),
        user = s.target.login_user,
        key = quote(s.login_key),
        ver = quote(&s.agent.version),
        send = SEND_AGENT,
        send_credentials = SEND_CREDENTIALS,
        seed_len = s.seed_len,
        size = s.agent.size,
        sha = quote(&s.agent.sha256),
        role_settings = quote(&role_settings),
        env = quote(&env),
        unit = quote(&unit),
        done = DONE,
        id_file = orbit_proto::identity::NODE_ID_FILE,
        node_id = quote(&s.node_id.to_string()),
        hub_epoch = s.hub_epoch,
        max_skew = MAX_BOOTSTRAP_SKEW_SECS,
    )
}

/// A stand-in for the SSH step in tests.
#[cfg(any(test, feature = "test-fixtures"))]
pub mod testing {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Records each target and answers `outcome` (success when `None`), after `gate` opens when one is set.
    #[derive(Default)]
    pub struct FakeBootstrap {
        pub targets: Mutex<Vec<Target>>,
        pub seeds: Mutex<Vec<String>>,
        pub wireguard_peers: Mutex<Vec<Option<Value>>>,
        pub wireguard_public_key: Option<String>,
        pub outcome: Option<String>,
        pub gate: Option<Arc<tokio::sync::Notify>>,
    }

    impl Bootstrap for FakeBootstrap {
        fn run<'a>(
            &'a self,
            target: &'a Target,
            nats_seed: &'a str,
            wireguard_peer: Option<&'a Value>,
            _agent: Option<&'a Agent>,
        ) -> BoxFuture<'a, Result<Value, String>> {
            Box::pin(async move {
                self.targets
                    .lock()
                    .expect("fake bootstrap lock poisoned")
                    .push(target.clone());
                self.seeds
                    .lock()
                    .expect("fake bootstrap lock poisoned")
                    .push(nats_seed.to_owned());
                self.wireguard_peers
                    .lock()
                    .expect("fake bootstrap lock poisoned")
                    .push(wireguard_peer.cloned());
                if let Some(gate) = &self.gate {
                    gate.notified().await;
                }
                match &self.outcome {
                    Some(error) => Err(error.clone()),
                    None => {
                        let mut result = json!({"agent_copied": false});
                        if let Some(key) = &self.wireguard_public_key
                            && wireguard_peer.is_some()
                        {
                            result["wireguard_public_key"] = json!(key);
                        }
                        Ok(result)
                    }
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
            prefix: "orbit-alt".into(),
            wireguard_interface: None,
            agent_nats_url: "nats://10.232.2.11:4222".into(),
            hub_url: None,
            firewall_ports: crate::firewall::HubPorts::default().transport(),
            subject_prefix: "alt".into(),
            key_dir: "/etc/orbit/ssh".into(),
        }
    }

    fn agent() -> Agent {
        Agent {
            path: "/opt/orbit-alt-agent/abc/bin/orbit-agent".into(),
            version: "abc".into(),
            size: 42,
            sha256: "00".repeat(32),
        }
    }

    const NODE_ID: &str = "7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11";

    fn node_id() -> NodeId {
        NODE_ID.parse().unwrap()
    }

    fn target() -> Target {
        Target {
            name: "app-dev".into(),
            host: "10.232.2.12".into(),
            ssh_port: 22,
            ssh_user: "root".into(),
            ssh_key: HUB_KEY.into(),
            ssh_host_fingerprint: "SHA256:x".into(),
            login_user: "orbit".into(),
            http_port: 8080,
            https_port: 8443,
            harden_ssh: true,
            instance_proxy: None,
            roles: vec![],
            settings: orbit_proto::RoleSettings {
                caddy_http_port: Some(8080),
                caddy_https_port: Some(8443),
                ..Default::default()
            },
        }
    }

    fn render() -> String {
        render_for(&target())
    }

    fn render_for(target: &Target) -> String {
        script(&Script {
            settings: &settings(),
            target,
            node_id: node_id(),
            login_key: "ssh-ed25519 AAAA",
            agent: &agent(),
            seed_len: 58,
            wireguard_len: None,
            hub_epoch: 1_765_800_000,
            hub_public_key: "HUB-KEY",
        })
    }

    /// Nodes trust the Hub's own key, so a Hub without it neither takes another one from the folder nor makes one.
    #[tokio::test]
    async fn a_hub_starts_only_with_its_own_key() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let made = std::process::Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(dir.path().join(name))
                .status()
                .unwrap();
            assert!(made.success());
        };
        let start = || {
            SshBootstrap::new(Settings {
                key_dir: dir.path().into(),
                ..settings()
            })
        };
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        let refused = async || {
            let before = files();
            let error = start().await.err().unwrap();
            assert!(error.contains("read SSH key"), "{error}");
            assert!(
                error.contains(dir.path().join(HUB_KEY).to_str().unwrap()),
                "{error}"
            );
            assert_eq!(files(), before);
        };
        refused().await;
        make("other");
        refused().await;
        make(HUB_KEY);
        let public = std::fs::read_to_string(dir.path().join("hub.pub")).unwrap();
        assert!(public.starts_with(start().await.unwrap().hub.public_key()));
    }

    #[test]
    fn script_dials_the_effective_brokers_agent_url_and_ports() {
        let stored = crate::db::broker::BrokerSettings::new(
            crate::db::broker::BrokerOwner::External,
            "nats://127.0.0.1:4322",
            "tls://10.8.0.1:4323",
        )
        .unwrap();
        let broker = crate::state::EffectiveBroker::from_stored(&stored);
        let ports =
            crate::firewall::HubPorts::for_broker("127.0.0.1:8080", &broker, None, 51820).unwrap();
        let settings = Settings {
            agent_nats_url: broker.agent_url().to_owned(),
            firewall_ports: ports.transport(),
            ..settings()
        };
        let s = script(&Script {
            settings: &settings,
            target: &target(),
            node_id: node_id(),
            login_key: "ssh-ed25519 AAAA",
            agent: &agent(),
            seed_len: 58,
            wireguard_len: None,
            hub_epoch: 1_765_800_000,
            hub_public_key: "HUB-KEY",
        });
        assert!(s.contains("ORBIT_NATS_URL=tls://10.8.0.1:4323\n"));
        assert!(
            !s.contains("4322\nORBIT_NODE"),
            "the Hub's loopback URL stays off nodes"
        );
        assert!(s.contains(r#""nats":4322,"agent_nats":4323"#));
    }

    /// The agent's environment names the origin exactly as the Hub is configured, or not at all: the broker address the
    /// script does carry never stands in for it.
    #[test]
    fn script_gives_the_node_the_configured_hub_url_or_none() {
        assert!(!render().contains(orbit_proto::hub_url::VAR));
        for url in ["https://hub.example.com:8443", "http://[fd00::1]:8080"] {
            let settings = Settings {
                hub_url: Some(url.into()),
                ..settings()
            };
            let s = script(&Script {
                settings: &settings,
                target: &target(),
                node_id: node_id(),
                login_key: "ssh-ed25519 AAAA",
                agent: &agent(),
                seed_len: 58,
                wireguard_len: None,
                hub_epoch: 1_765_800_000,
                hub_public_key: "HUB-KEY",
            });
            assert!(s.contains(&format!(
                "\nORBIT_HUB_PUBLIC_KEY=HUB-KEY\nORBIT_HUB_URL={url}'"
            )));
        }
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
    fn checks_machine_before_creating_the_account_or_writing_files() {
        use orbit_proto::role_settings::LinuxArchitecture;
        let mut t = target();
        for arch in [LinuxArchitecture::X86_64, LinuxArchitecture::Aarch64] {
            t.settings.linux_architecture = Some(arch);
            let script = render_for(&t);
            let check = script
                .find(&format!(r#""$(uname -m)" != "{}""#, arch.machine()))
                .unwrap();
            assert!(check < script.find("useradd --create-home").unwrap());
            assert!(check < script.find("check_identity \"/var/lib/").unwrap());
        }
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
        assert!(s.contains("ExecStart=/opt/orbit-alt-agent/current/bin/orbit-agent"));
        assert!(s.contains(r#"ag="/opt/$p-agent""#));
        assert!(!s.contains("-runtime"));
        assert!(s.contains("EnvironmentFile=/etc/orbit-alt/agent.env"));
        assert!(s.contains(
            "ORBIT_NATS_URL=nats://10.232.2.11:4222\nORBIT_NODE=app-dev\nORBIT_NODE_ID=7d9f1c1e-5b1a-4c57-9c1c-3b1f0e6a2d11\nORBIT_SUBJECT_PREFIX=alt\nORBIT_NATS_CREDENTIALS=/etc/orbit-alt/nats.nkey\nORBIT_NAME_PREFIX=orbit-alt\nORBIT_AGENT_UNIT=orbit-alt-agent.service\nORBIT_HUB_PUBLIC_KEY=HUB-KEY'"
        ));
        assert!(s.contains(
            r#"ORBIT_FIREWALL_PORTS='\''{"nats":4222,"agent_nats":4222,"realtime":null,"wireguard":51820,"bulk":4460,"bus":4470}'\''"#
        ));
        assert!(s.contains(
            r#"put "/var/lib/$p/agent/role-settings.json" 0600 '{"caddy_http_port":8080,"caddy_https_port":8443}'"#
        ));
        for env_key in [
            "ORBIT_HTTP_PORT",
            "ORBIT_HTTPS_PORT",
            "ORBIT_INSTANCE_PROJECT",
            "ORBIT_INSTANCE_POOL",
            "ORBIT_ZFS_PARENT_DATASET",
            "ORBIT_ZFS_ARC_MAX",
            "ORBIT_MAILPIT_SMTP_PORT",
            "ORBIT_MAILPIT_UI_PORT",
        ] {
            assert!(!s.contains(env_key), "agent.env must not carry {env_key}");
        }
        assert!(!s.contains("ORBIT_INSTANCE_PROXY"));
        assert!(s.contains("head -c 42 | dd of=\"$tmp\" oflag=nofollow status=none"));
        assert!(s.contains(&format!(
            r#"if ! [ -x "$ag/current/bin/orbit-agent" ] || [ "$(sha256sum < "$ag/current/bin/orbit-agent" | cut -d' ' -f1)" != '{}' ]; then"#,
            agent().sha256,
        )));
        assert!(s.contains(r#"[ -e "$ag" ] && ! [ -w "$ag" ]"#));
        assert!(!s.contains(SEND_WIREGUARD));
        assert!(s.contains("After=network-online.target orbit-vpn@orbit-alt.service"));
        // The seed arrives on stdin, owned by root and mode 0600, and replaces the old one only when it differs.
        assert!(s.contains(
            "echo orbit:send-credentials\nhead -c 58 | dd of=\"$tmp\" oflag=nofollow status=none"
        ));
        assert!(s.contains(r#"creds="/etc/$p/nats.nkey""#));
        assert!(s.contains(r#"chmod 0600 "$tmp"; mv -f "$tmp" "$creds""#));
        assert!(s.ends_with("echo orbit:done\n"));
        // Ubuntu-only check runs before user creation.
        let ubuntu_pos = s.find("check_ubuntu /etc/os-release").unwrap();
        let useradd_pos = s.find("useradd --create-home").unwrap();
        assert!(ubuntu_pos < useradd_pos);
        // Account identity, symlink refusal, `.orbit`, and O_NOFOLLOW writes are in the script.
        assert!(s.contains(r#"check_account_identity "$u" "$uid" "$home""#));
        assert!(s.contains(r#"real_dir "$home""#));
        assert!(s.contains(r#"opt_real_dir "$home/.ssh""#));
        assert!(s.contains(r#"opt_real_dir "$home/.orbit""#));
        assert!(s.contains(r#"opt_real_file "$keys""#));
        assert!(s.contains("opt_real_dir /etc/sudoers.d"));
        assert!(s.contains(r#"opt_real_file "$rule""#));
        assert!(s.contains("conv=excl oflag=nofollow"));
        assert!(s.contains("iflag=nofollow"));
        assert!(s.contains("oflag=append,nofollow conv=notrunc"));
        // Root login stays: closing it is the agent's node.setup.
        assert!(!s.contains("PermitRootLogin"));
    }

    fn run_guard(body: &str) -> std::process::Output {
        std::process::Command::new("sh")
            .args(["-eu", "-c", &format!("{BOOTSTRAP_GUARDS}\n{body}")])
            .output()
            .unwrap()
    }

    #[test]
    fn ubuntu_check_accepts_resolute_and_refuses_other_or_malformed_os_release() {
        let dir = tempfile::tempdir().unwrap();
        let os_release = dir.path().join("os-release");
        let injected = dir.path().join("injected");

        for ok in [
            "ID=ubuntu\nVERSION_CODENAME=resolute\n",
            "NAME=\"Ubuntu\"\nID=\"ubuntu\"\nVERSION_CODENAME='resolute'\n",
        ] {
            std::fs::write(&os_release, ok).unwrap();
            let out = run_guard(&format!(
                "check_ubuntu {}",
                quote(&os_release.to_string_lossy())
            ));
            assert!(
                out.status.success(),
                "{ok:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let cmd_injection = format!(
            "ID=ubuntu\nVERSION_CODENAME=$(touch {})\n",
            injected.display()
        );
        for bad in [
            "ID=debian\nVERSION_CODENAME=resolute\n",
            "ID=ubuntu\nVERSION_CODENAME=noble\n",
            "ID=ubuntu\nID=ubuntu\nVERSION_CODENAME=resolute\n",
            "VERSION_CODENAME=resolute\n",
            "ID=ubuntu\nVERSION_CODENAME='resolute\n",
            "",
            &cmd_injection,
        ] {
            std::fs::write(&os_release, bad).unwrap();
            let out = run_guard(&format!(
                "check_ubuntu {}",
                quote(&os_release.to_string_lossy())
            ));
            assert!(!out.status.success(), "{bad:?} should be refused");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("node.bootstrap_os_unsupported"),
                "{bad:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(
            !injected.exists(),
            "check_ubuntu must never execute /etc/os-release content"
        );

        let missing = dir.path().join("missing-os-release");
        let out = run_guard(&format!(
            "check_ubuntu {}",
            quote(&missing.to_string_lossy())
        ));
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("node.bootstrap_os_unsupported"));
    }

    #[test]
    fn account_identity_check_refuses_uid_zero_and_unsafe_homes() {
        assert!(
            run_guard("check_account_identity orbit 1001 /home/orbit")
                .status
                .success()
        );
        for (uid, home) in [
            ("0", "/home/orbit"),
            ("1001", ""),
            ("1001", "/"),
            ("1001", "home/orbit"),
        ] {
            let out = run_guard(&format!(
                "check_account_identity orbit {uid} {}",
                quote(home)
            ));
            assert!(!out.status.success(), "uid={uid} home={home:?} should fail");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("node.bootstrap_failed"),
                "uid={uid} home={home:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn path_guards_refuse_symlinks_and_wrong_types() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = dir.path().join("real");
        let link_dir = dir.path().join("link-dir");
        let real_file = dir.path().join("file");
        let link_file = dir.path().join("link-file");
        let missing = dir.path().join("missing");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(&real_file, b"unrelated key").unwrap();
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

        assert!(
            run_guard(&format!("real_dir {}", quote(&real_dir.to_string_lossy())))
                .status
                .success()
        );
        assert!(
            run_guard(&format!(
                "opt_real_dir {}",
                quote(&missing.to_string_lossy())
            ))
            .status
            .success()
        );
        assert!(
            run_guard(&format!(
                "opt_real_file {}",
                quote(&missing.to_string_lossy())
            ))
            .status
            .success()
        );

        for bad in [
            format!("real_dir {}", quote(&link_dir.to_string_lossy())),
            format!("real_dir {}", quote(&real_file.to_string_lossy())),
            format!("real_dir {}", quote(&missing.to_string_lossy())),
            format!("opt_real_dir {}", quote(&link_dir.to_string_lossy())),
            format!("opt_real_dir {}", quote(&real_file.to_string_lossy())),
            format!("opt_real_file {}", quote(&link_file.to_string_lossy())),
            format!("opt_real_file {}", quote(&real_dir.to_string_lossy())),
        ] {
            let out = run_guard(&bad);
            assert!(!out.status.success(), "{bad} should fail");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("node.bootstrap_unsafe"),
                "{bad}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    /// Returns whether the host `dd` supports the GNU/uutils flags used by the Ubuntu bootstrap
    /// guards (`conv=excl`, `iflag=nofollow`, `oflag=append,nofollow`, `conv=notrunc`, `status=none`).
    /// macOS ships BSD `dd`, which rejects `conv=excl` and `iflag`/`oflag`.
    fn host_dd_supports_excl_and_nofollow(dir: &Path) -> bool {
        let probe = dir.join("dd-probe");
        let mut of_probe = std::ffi::OsString::from("of=");
        of_probe.push(&probe);
        let mut if_probe = std::ffi::OsString::from("if=");
        if_probe.push(&probe);

        let create = std::process::Command::new("dd")
            .arg("if=/dev/null")
            .arg(&of_probe)
            .args(["conv=excl", "oflag=nofollow", "status=none"])
            .output()
            .is_ok_and(|o| o.status.success());
        let read = create
            && std::process::Command::new("dd")
                .arg(&if_probe)
                .args(["of=/dev/null", "iflag=nofollow", "status=none"])
                .output()
                .is_ok_and(|o| o.status.success());
        let append = read
            && std::process::Command::new("dd")
                .arg("if=/dev/null")
                .arg(&of_probe)
                .args(["oflag=append,nofollow", "conv=notrunc", "status=none"])
                .output()
                .is_ok_and(|o| o.status.success());
        let _ = std::fs::remove_file(&probe);
        append
    }

    #[test]
    fn append_key_uses_o_nofollow_and_handles_missing_newline() {
        use std::os::unix::fs::MetadataExt as _;

        let dir = tempfile::tempdir().unwrap();
        if !host_dd_supports_excl_and_nofollow(dir.path()) {
            #[cfg(target_os = "linux")]
            panic!(
                "Linux host dd must support conv=excl, iflag=nofollow, and oflag=append,nofollow"
            );
            #[cfg(not(target_os = "linux"))]
            {
                eprintln!(
                    "skipping append_key_uses_o_nofollow_and_handles_missing_newline: \
                     host dd does not support conv=excl and iflag/oflag=nofollow"
                );
                return;
            }
        }
        let created = dir.path().join("fresh_authorized_keys");
        let dangling_target = dir.path().join("dangling_target");
        let dangling_link = dir.path().join("dangling_link");
        std::os::unix::fs::symlink(&dangling_target, &dangling_link).unwrap();

        // create_key_file creates a 0600 regular file with conv=excl + O_NOFOLLOW.
        let out = run_guard(&format!(
            "create_key_file {}",
            quote(&created.to_string_lossy())
        ));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(std::fs::metadata(&created).unwrap().mode() & 0o777, 0o600);

        // create_key_file on a dangling symlink must fail via conv=excl + O_NOFOLLOW without creating the target.
        assert!(
            !run_guard(&format!(
                "create_key_file {}",
                quote(&dangling_link.to_string_lossy())
            ))
            .status
            .success()
        );
        assert!(!dangling_target.exists());

        let real_file = dir.path().join("authorized_keys");
        let link_file = dir.path().join("authorized_keys.link");
        std::fs::write(&real_file, b"unrelated key").unwrap();
        std::os::unix::fs::symlink(&real_file, &link_file).unwrap();

        // Directly calling append_key on a symlink must fail via kernel O_NOFOLLOW without modifying the target.
        let through_link = run_guard(&format!(
            "append_key 'ssh-ed25519 EVIL' {}",
            quote(&link_file.to_string_lossy())
        ));
        assert!(!through_link.status.success());
        assert_eq!(
            std::fs::read_to_string(&real_file).unwrap(),
            "unrelated key"
        );

        // Appending a key to a real file without a trailing newline inserts a newline first and never duplicates.
        let append = format!(
            "append_key 'ssh-ed25519 GATEWAY' {}",
            quote(&real_file.to_string_lossy())
        );
        assert!(run_guard(&append).status.success());
        assert!(run_guard(&append).status.success());
        assert_eq!(
            std::fs::read_to_string(&real_file).unwrap(),
            "unrelated key\nssh-ed25519 GATEWAY\n"
        );
    }

    #[test]
    fn the_instance_proxy_goes_into_the_agent_config() {
        let mut t = target();
        t.instance_proxy = Some("http://10.253.0.1:3128".into());
        assert!(render_for(&t).contains(
            "ORBIT_AGENT_UNIT=orbit-alt-agent.service\nORBIT_HUB_PUBLIC_KEY=HUB-KEY\nORBIT_INSTANCE_PROXY=http://10.253.0.1:3128'"
        ));
    }

    #[test]
    fn wireguard_bootstrap_runs_between_agent_install_and_service_start() {
        let mut s = settings();
        s.wireguard_interface = Some("orbit".into());
        let out = script(&Script {
            settings: &s,
            target: &target(),
            node_id: node_id(),
            login_key: "ssh-ed25519 AAAA",
            agent: &agent(),
            seed_len: 58,
            wireguard_len: Some(123),
            hub_epoch: 1_765_800_000,
            hub_public_key: "HUB-KEY",
        });
        assert!(out.contains(
            "ORBIT_AGENT_UNIT=orbit-alt-agent.service\nORBIT_HUB_PUBLIC_KEY=HUB-KEY\nORBIT_WIREGUARD_INTERFACE=orbit'"
        ));
        assert!(out.contains(
            "echo orbit:send-wireguard\n  head -c 123 | dd of=\"$wg_tmp\" oflag=nofollow status=none"
        ));
        assert!(out.contains("wireguard-bootstrap --interface 'orbit'"));
        assert!(out.contains("After=network-online.target orbit-vpn@orbit.service"));
        let install = out.find("mv -T").unwrap();
        let wireguard = out.find(SEND_WIREGUARD).unwrap();
        let start = out.find("systemctl restart").unwrap();
        assert!(install < wireguard && wireguard < start);
        assert!(
            std::process::Command::new("sh")
                .args(["-n", "-c", &out])
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn wireguard_reply_requires_one_canonical_key() {
        let key = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=";
        let marker = format!("{WIREGUARD_PUBLIC_KEY}{key}");
        assert_eq!(
            wireguard_public_key(&[SEND_WIREGUARD, &marker, DONE]),
            Ok(key)
        );
        assert!(wireguard_public_key(&[DONE]).is_err());
        assert!(wireguard_public_key(&[&marker, &marker, DONE]).is_err());
        let invalid = format!("{WIREGUARD_PUBLIC_KEY}{}", key.trim_end_matches('='));
        assert!(wireguard_public_key(&[&invalid, DONE]).is_err());
    }

    /// A host that still has another node's agent, as a removal on the Hub alone leaves it. The script stops there before it touches
    /// anything. One without a stored identity, or with this node's, is set up.
    #[test]
    fn a_host_that_is_another_node_is_left_as_it_is() {
        use std::os::unix::fs::PermissionsExt as _;

        let bin = tempfile::tempdir().unwrap();
        if !host_dd_supports_excl_and_nofollow(bin.path()) {
            return;
        }
        // The first command that changes a host. A test goes no further.
        let trap = "#!/bin/sh\necho reached >> \"$ORBIT_TEST_REACHED\"\nexit 9\n";
        for name in ["useradd", "systemctl", "install", "mv", "visudo"] {
            let path = bin.path().join(name);
            std::fs::write(&path, trap).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let own = node_id().to_string();
        let other = "0d2c1a2e-6f0a-4f0e-8a51-7f3c8f6f0b77";
        for (stored, goes_on) in [(None, true), (Some(&*own), true), (Some(other), false)] {
            let host = tempfile::tempdir().unwrap();
            let root = host.path().to_str().unwrap();
            let kept = [
                ("etc/orbit-alt/nats.nkey", "synthetic-former-seed"),
                ("etc/orbit-alt/agent.env", "ORBIT_NODE=former"),
                ("var/lib/orbit-alt/agent/journal/op", "{}"),
            ];
            for (path, text) in kept {
                let path = host.path().join(path);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            let file = host.path().join("var/lib/orbit-alt/agent/node_id");
            if let Some(stored) = stored {
                std::fs::write(&file, format!("{stored}\n")).unwrap();
            }
            let reached = bin.path().join("reached");
            let _ = std::fs::remove_file(&reached);
            let script = render()
                .replace("check_ubuntu /etc/os-release", ":")
                .replace("$(uname -m)", "x86_64")
                .replace("check_clock 1765800000 15", ":")
                .replace("u=orbit\n", "u=orbit-test-nobody\n")
                .replace("/var/lib/", &format!("{root}/var/lib/"))
                .replace("/etc/", &format!("{root}/etc/"))
                .replace("/opt/", &format!("{root}/opt/"));
            let path = std::env::var("PATH").unwrap_or_default();
            let out = std::process::Command::new("sh")
                .args(["-c", &script])
                .env("PATH", format!("{}:{path}", bin.path().display()))
                .env("ORBIT_TEST_REACHED", &reached)
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap();
            assert!(!out.status.success(), "the test's own commands stop it");
            assert_eq!(reached.exists(), goes_on, "{stored:?}");
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert_eq!(
                said.contains("node.bootstrap_identity_conflict"),
                !goes_on,
                "{said}"
            );
            assert!(!said.contains("synthetic"), "{said}");
            for (path, text) in kept {
                assert_eq!(
                    std::fs::read_to_string(host.path().join(path)).unwrap(),
                    text
                );
            }
            let left = std::fs::read_to_string(&file).ok();
            assert_eq!(left.as_deref().map(str::trim), stored);
        }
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

    #[test]
    fn bootstrap_clock_check_runs_before_mutations_enforces_threshold_and_never_mutates() {
        use std::os::unix::fs::PermissionsExt as _;

        let rendered = render();
        let os_pos = rendered.find("check_ubuntu /etc/os-release").unwrap();
        let clock_pos = rendered.find("check_clock 1765800000 15").unwrap();
        let user_pos = rendered.find("useradd --create-home").unwrap();
        assert!(os_pos < clock_pos && clock_pos < user_pos);
        // Strictly read-only: no service starts, clock steps, or polling sleeps inside check_clock.
        let check_clock_fn = rendered
            .split("check_clock() {")
            .nth(1)
            .unwrap()
            .split("check_account_identity() {")
            .next()
            .unwrap();
        for forbidden in [
            "systemctl start",
            "systemctl restart",
            "systemctl enable",
            "makestep",
            "set-time",
            "set-ntp",
            "date -s",
            "sleep ",
        ] {
            assert!(
                !check_clock_fn.contains(forbidden),
                "bootstrap clock check must stay read-only, found {forbidden:?}"
            );
        }

        // Run check_clock with fake read-only/mutation-trapping binaries in PATH.
        let dir = tempfile::tempdir().unwrap();
        let mut_log = dir.path().join("mutations.log");
        let write_bin = |name: &str, body: &str| {
            let p = dir.path().join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_bin(
            "systemctl",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"is-active\" ]; then exit 1; fi\necho \"systemctl $*\" >> {}\nexit 99\n",
                quote(&mut_log.to_string_lossy())
            ),
        );
        write_bin(
            "timedatectl",
            &format!(
                "#!/bin/sh\nif [ \"$1\" = \"show\" ]; then echo \"no\"; exit 0; fi\necho \"timedatectl $*\" >> {}\nexit 99\n",
                quote(&mut_log.to_string_lossy())
            ),
        );
        write_bin(
            "chronyc",
            &format!(
                "#!/bin/sh\necho \"chronyc $*\" >> {}\nexit 99\n",
                quote(&mut_log.to_string_lossy())
            ),
        );
        write_bin("systemd-detect-virt", "#!/bin/sh\nexit 1\n");

        let run_clock = |node_epoch: i64| {
            let script = format!("set -eu\n{BOOTSTRAP_GUARDS}\ncheck_clock 1765800000 15\n");
            let path = format!(
                "{}:{}",
                dir.path().display(),
                std::env::var("PATH").unwrap_or_default()
            );
            std::process::Command::new("sh")
                .args(["-c", &script])
                .env("PATH", path)
                .env("ORBIT_TEST_CLOCK_EPOCH", node_epoch.to_string())
                .output()
                .unwrap()
        };

        // Within threshold (+/-15s) succeeds and emits parseable orbit:clock line.
        for offset in [-15_i64, 0, 15] {
            let out = run_clock(1_765_800_000 + offset);
            assert!(
                out.status.success(),
                "offset={offset} stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stdout = String::from_utf8_lossy(&out.stdout);
            let lines: Vec<&str> = stdout.lines().collect();
            let parsed = clock_status(&lines).expect("clock status line");
            assert_eq!(parsed["skew_seconds"], offset.abs());
            assert_eq!(parsed["synchronized"], false);
            assert_eq!(parsed["service"], "none");
        }

        // Beyond threshold (+/-16s) fails closed with node.bootstrap_clock_skew and zero mutations.
        for offset in [-16_i64, 16] {
            let out = run_clock(1_765_800_000 + offset);
            assert!(!out.status.success(), "offset={offset} must fail");
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("node.bootstrap_clock_skew"),
                "offset={offset} stderr={stderr}"
            );
        }
        assert!(
            !mut_log.exists(),
            "check_clock invoked a mutating command: {:?}",
            std::fs::read_to_string(&mut_log)
        );
    }
}
