//! Updates the Hub host's own NATS broker auth config during a Gateway release.
//!
//! Runs inside the transient `release-swap` systemd unit (as root, outside the Hub unit's
//! cgroup and mount sandbox) using the new release binary's `nats-config` renderer, before the
//! Gateway symlink flips or the new Hub starts.
//!
//! Rolling back the Hub does not revert this file: newer broker configs are a superset that the
//! older Hub accepts. `orbit-hub hub-rename` applies it too, as the Hub's NATS user rotates.
//!
//! The broker's main config is the host's own, except for one setting: without a `max_file_store` the broker has no room
//! to reserve every node's object buckets ([`orbit_proto::nats::MAX_FILE`]), so it is added when missing.
//!
//! `nats-server` refuses to reload a config whose auth callout lets in other users or that sets `max_file_store`, and
//! then takes nothing of it. Such a change restarts the broker instead; every other one reloads it.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use orbit_hub_core::db::{broker::BrokerOwner, nats_user::Phase};
use orbit_hub_core::{EffectiveBroker, nats_auth};
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use tokio::time::timeout;

/// Systemd units that run a local NATS broker on a Hub host, checked in order:
/// `orbit-nats.service` on the serving Hub host, `nats-server.service` in inner/dev fleets.
const BROKER_UNITS: [&str; 2] = ["orbit-nats.service", "nats-server.service"];
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(90);
const DEFAULT_AUTH_MODE: u32 = 0o640;

/// The local include-based NATS broker discovered on the Hub host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LocalBroker {
    pub unit: String,
    pub binary: PathBuf,
    pub main_config: PathBuf,
    pub auth_config: PathBuf,
    auth_include: String,
}

/// Outcome of applying the Hub host's broker auth config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Rendered config matched the live file: no write, no reload.
    Unchanged,
    /// Rendered config differed, passed validation, was written atomically, and the broker runs on it.
    Updated,
}

/// Output of invoking the new release binary's `nats-config` renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rendered {
    pub auth: Vec<u8>,
    /// True when `ORBIT_NATS_WS_PEM` changed on disk during rendering (for example, a leaf renewal
    /// when fewer than `RENEW_DAYS` remained). Even if `auth` text is unchanged (it names only the
    /// PEM path), the broker must still validate and reload to serve the new leaf.
    pub pem_changed: bool,
}

pub(super) trait BrokerHost {
    async fn render(&mut self) -> Result<Rendered>;
    async fn validate(&mut self, main_config: &Path) -> Result<()>;
    async fn reload(&mut self) -> Result<()>;
    async fn restart(&mut self) -> Result<()>;
}

/// What makes a local broker the launching Hub's own. A host may also run another fleet's broker
/// under a stock unit name, and this Hub's rendered config would lock that fleet out.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HubIdentity {
    owner: BrokerOwner,
    /// The issuer and both of the Hub's users, from `ORBIT_NATS_SEED`. Which of the users the broker admits depends
    /// on how far their rotation is.
    keys: orbit_proto::nats::Authorization,
}

impl HubIdentity {
    /// Reads the broker the running Hub uses (its stored record, else its environment) and its keys.
    /// Blocking: it opens the database, and dials the old broker of a pending relocation.
    fn read(env: &[(OsString, OsString)], database: &Path) -> Result<Self> {
        let value = |name| {
            env_value(env, name)
                .map(|value| value.to_str().map(str::to_owned))
                .map(|value| value.with_context(|| format!("{name} must be UTF-8")))
                .transpose()
        };
        let broker = EffectiveBroker::resolve(
            database,
            value("ORBIT_NATS_URL")?,
            value("ORBIT_AGENT_NATS_URL")?,
        )?;
        let seed = zeroize::Zeroizing::new(
            value("ORBIT_NATS_SEED")?.context("the running Gateway has no ORBIT_NATS_SEED")?,
        );
        Ok(Self {
            owner: broker.owner(),
            keys: nats_auth::Keys::from_seed(&seed)?.authorization_in(Phase::Admitted),
        })
    }

    /// Whether a live auth config already admits this Hub: it names the issuer and one of the Hub's users outside
    /// comments.
    /// An environment-only Hub counts as its broker's owner wherever that broker runs, so ownership
    /// alone never proves that a local one is its own.
    fn admitted_by(&self, auth: &str) -> bool {
        let named = |key: &str| {
            auth.lines().map(strip_comment).any(|line| {
                line.split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| word == key)
            })
        };
        named(&self.keys.issuer) && self.keys.users().into_iter().any(named)
    }
}

/// The one of `brokers` that serves this Hub. None for an external broker, and none when no local
/// broker's live config admits this Hub. A broker that cannot be inspected fails the release only
/// when this Hub's own is not found: it may be the one.
fn own_broker(hub: &HubIdentity, brokers: Vec<Result<LocalBroker>>) -> Result<Option<LocalBroker>> {
    if hub.owner == BrokerOwner::External {
        return Ok(None);
    }
    let mut unread = None;
    for broker in brokers {
        let read = broker.and_then(|broker| match fs::read_to_string(&broker.auth_config) {
            Ok(auth) => Ok(hub.admitted_by(&auth).then_some(broker)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err).with_context(|| format!("read {}", broker.auth_config.display())),
        });
        match read {
            Ok(Some(own)) => return Ok(Some(own)),
            Ok(None) => {}
            Err(err) => unread = unread.or(Some(err)),
        }
    }
    unread.map_or(Ok(None), Err)
}

/// Renders the Hub host's broker config with `new_binary` (using the running Gateway's
/// environment), validates any change with the running broker's `nats-server -t -c`, writes the
/// included `nats-auth.conf` atomically preserving owner and mode, and reloads or restarts the broker.
///
/// Returns `Ok(None)` when the Hub host does not run this Hub's own include-based NATS broker (for
/// example, when the broker lives on a dedicated `nats`-role node, or the local one serves another
/// fleet). Nothing is rendered, written or reloaded then.
///
/// `restart` restarts the broker even when its config already matches: the running process may have read an older one.
pub(crate) async fn apply_on_host(
    new_binary: &Path,
    gateway_pid: u32,
    database: &Path,
    restart: bool,
) -> Result<Option<Outcome>> {
    let bytes = fs::read(format!("/proc/{gateway_pid}/environ"))
        .with_context(|| format!("read environment of running Gateway process {gateway_pid}"))?;
    let env = parse_proc_environ(&bytes);
    let hub = tokio::task::spawn_blocking({
        let (env, database) = (env.clone(), database.to_path_buf());
        move || HubIdentity::read(&env, &database)
    })
    .await?
    .context("identify the running Gateway's NATS broker")?;
    if hub.owner == BrokerOwner::External {
        return Ok(None);
    }
    let brokers = discover_local_brokers().await;
    apply_to_own(&hub, brokers, restart, |broker| SystemBroker {
        new_binary: new_binary.to_path_buf(),
        env,
        database: database.to_path_buf(),
        broker,
    })
    .await
}

async fn apply_to_own<H: BrokerHost>(
    hub: &HubIdentity,
    brokers: Vec<Result<LocalBroker>>,
    restart: bool,
    host: impl FnOnce(LocalBroker) -> H,
) -> Result<Option<Outcome>> {
    let Some(broker) = own_broker(hub, brokers)? else {
        return Ok(None);
    };
    let mut host = host(broker.clone());
    let outcome = apply(
        &broker.main_config,
        &broker.auth_config,
        &broker.auth_include,
        &mut host,
    )
    .await?;
    if restart && outcome == Outcome::Unchanged {
        host.restart()
            .await
            .context("restart the Hub's NATS broker")?;
        return Ok(Some(Outcome::Updated));
    }
    Ok(Some(outcome))
}

pub(super) async fn apply(
    main_config: &Path,
    auth_config: &Path,
    auth_include: &str,
    host: &mut impl BrokerHost,
) -> Result<Outcome> {
    let rendered = host
        .render()
        .await
        .context("render NATS broker config with the new Gateway binary")?;
    ensure!(
        !rendered.auth.is_empty(),
        "new Gateway binary rendered an empty NATS broker config"
    );

    let live = match fs::read(auth_config) {
        Ok(bytes) => Some(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(err).with_context(|| format!("read {}", auth_config.display()));
        }
    };
    let auth_changed = live.as_deref() != Some(rendered.auth.as_slice());
    let main = fs::read_to_string(main_config)
        .with_context(|| format!("read {}", main_config.display()))?;
    let limited = with_store_limit(&main).with_context(|| main_config.display().to_string())?;
    if !auth_changed && !rendered.pem_changed && limited.is_none() {
        return Ok(Outcome::Unchanged);
    }

    // Validate in a scratch directory before touching the live auth file.
    let check_dir = tempfile::Builder::new()
        .prefix("orbit-nats-check-")
        .tempdir()
        .context("create temporary NATS validation directory")?;
    let staged_main = stage_validation_config(
        main_config,
        limited.as_deref().unwrap_or(&main),
        auth_include,
        &rendered.auth,
        check_dir.path(),
    )?;
    host.validate(&staged_main)
        .await
        .context("validate candidate NATS broker config")?;
    drop(check_dir);

    if auth_changed {
        write_config(auth_config, &rendered.auth)?;
    }
    if let Some(limited) = &limited {
        write_config(main_config, limited.as_bytes())?;
    }
    let other_users = live
        .as_ref()
        .is_some_and(|live| callout_users(live) != callout_users(&rendered.auth));
    if other_users || limited.is_some() {
        if let Err(err) = host.restart().await {
            // The whole fleet needs a broker: the one that ran comes back.
            if let Some(live) = &live {
                write_config(auth_config, live)?;
            }
            if limited.is_some() {
                write_config(main_config, main.as_bytes())?;
            }
            host.restart()
                .await
                .context("restart the Hub's NATS broker on its previous config")?;
            return Err(err.context("restart the Hub's NATS broker; its previous config is back"));
        }
        return Ok(Outcome::Updated);
    }
    // A failed reload intentionally leaves the validated new file in place and fails the release
    // before the Gateway swap so the old Hub keeps running.
    host.reload()
        .await
        .context("reload the Hub's NATS broker")?;
    Ok(Outcome::Updated)
}

fn callout_users(auth: &[u8]) -> std::collections::BTreeSet<String> {
    orbit_broker_inspect::callout_users(&String::from_utf8_lossy(auth))
}

/// The broker's main config `text` with `max_file_store` in its `jetstream` block, or `None` when it already has it.
/// Another value is the host's own choice, which this never overwrites, but the broker would not start on a lower one.
fn with_store_limit(text: &str) -> Result<Option<String>> {
    use orbit_proto::nats::MAX_FILE;

    if let Some(set) = orbit_broker_inspect::value_of(text, "max_file_store") {
        ensure!(
            set == MAX_FILE,
            "max_file_store is {set}; set it to {MAX_FILE} or remove it, and deploy again"
        );
        return Ok(None);
    }
    let mut at = 0;
    for line in text.split_inclusive('\n') {
        let opens = strip_comment(line)
            .strip_prefix("jetstream")
            .is_some_and(|rest| {
                rest.trim_start()
                    .trim_start_matches([':', '='])
                    .trim_start()
                    .starts_with('{')
            });
        if opens && let Some(brace) = line.find('{') {
            let (head, rest) = text.split_at(at + brace + 1);
            let rest = rest.strip_prefix('\n').unwrap_or(rest);
            return Ok(Some(format!(
                "{head}\n  max_file_store: {MAX_FILE}\n{rest}"
            )));
        }
        at += line.len();
    }
    anyhow::bail!("no `jetstream {{` block to set max_file_store: {MAX_FILE} in")
}

fn write_config(path: &Path, candidate: &[u8]) -> Result<()> {
    let existing = fs::metadata(path).ok();
    let mode = existing
        .as_ref()
        .map_or(DEFAULT_AUTH_MODE, |meta| meta.mode() & 0o7777);
    let mut publish = orbit_atomic_file::Publish::new(mode);
    if let Some(meta) = existing {
        publish = publish.owner(meta.uid(), meta.gid());
    }
    publish
        .write(path, candidate)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Builds a temporary `nats.conf` beside the candidate auth file so `nats-server -t -c` validates
/// the candidate without touching live files. `nats-server` resolves `include` relative to the
/// config file's directory, so the candidate lives beside the temp `nats.conf`.
fn stage_validation_config(
    main_config: &Path,
    main_text: &str,
    auth_include: &str,
    candidate: &[u8],
    temp_dir: &Path,
) -> Result<PathBuf> {
    let main_dir = main_config
        .parent()
        .context("NATS config path has no parent directory")?;
    let candidate_name = "nats-auth.conf";
    fs::write(temp_dir.join(candidate_name), candidate)
        .context("write candidate NATS auth config for validation")?;

    let mut rewritten = String::with_capacity(main_text.len() + 64);
    let mut matched = false;
    let mut extra_count = 0usize;
    for line in main_text.lines() {
        match parse_include_line(line) {
            Some(target) if target == auth_include => {
                rewritten.push_str(&format!("include \"{candidate_name}\"\n"));
                matched = true;
            }
            Some(other) => {
                let source = resolve_include(main_dir, other);
                let link_name = format!("include-{extra_count}.conf");
                extra_count += 1;
                symlink(&source, temp_dir.join(&link_name)).with_context(|| {
                    format!("link additional NATS include {}", source.display())
                })?;
                rewritten.push_str(&format!("include \"{link_name}\"\n"));
            }
            None => {
                rewritten.push_str(line);
                rewritten.push('\n');
            }
        }
    }
    ensure!(
        matched,
        "{} no longer includes {auth_include}",
        main_config.display()
    );
    let staged_main = temp_dir.join("nats.conf");
    fs::write(&staged_main, rewritten).context("write temporary NATS config for validation")?;
    Ok(staged_main)
}

/// Every running stock broker unit with an auth include. Two fleets can each run one on the host.
async fn discover_local_brokers() -> Vec<Result<LocalBroker>> {
    let mut brokers = Vec::new();
    for unit in BROKER_UNITS {
        if let Some(pid) = unit_main_pid(unit).await {
            brokers.extend(inspect_broker(unit, pid).transpose());
        }
    }
    brokers
}

fn inspect_broker(unit: &str, pid: u32) -> Result<Option<LocalBroker>> {
    let cmdline = fs::read(format!("/proc/{pid}/cmdline"))
        .with_context(|| format!("read /proc/{pid}/cmdline for {unit}"))?;
    let binary = running_binary(pid, &cmdline)
        .with_context(|| format!("resolve nats-server binary for {unit} (pid {pid})"))?;
    let raw_config = config_arg(&cmdline)
        .with_context(|| format!("{unit} (pid {pid}) has no -c config argument"))?;
    let main_config = if Path::new(&raw_config).is_absolute() {
        PathBuf::from(&raw_config)
    } else {
        fs::read_link(format!("/proc/{pid}/cwd"))
            .with_context(|| format!("read /proc/{pid}/cwd for {unit}"))?
            .join(&raw_config)
    };
    let main_text = fs::read_to_string(&main_config)
        .with_context(|| format!("read {}", main_config.display()))?;
    let Some(auth_include) = find_auth_include(&main_text) else {
        return Ok(None);
    };
    let main_dir = main_config
        .parent()
        .context("NATS config path has no parent directory")?;
    let auth_config = resolve_include(main_dir, &auth_include);
    Ok(Some(LocalBroker {
        unit: unit.to_owned(),
        binary,
        main_config,
        auth_config,
        auth_include,
    }))
}

fn running_binary(pid: u32, cmdline: &[u8]) -> Result<PathBuf> {
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe"))
        && exe.is_file()
    {
        return Ok(exe);
    }
    let argv0 = cmdline
        .split(|&b| b == 0)
        .next()
        .filter(|arg| !arg.is_empty())
        .map(OsStr::from_bytes)
        .map(PathBuf::from);
    if let Some(path) = argv0
        && path.is_absolute()
        && path.is_file()
    {
        return Ok(path);
    }
    anyhow::bail!("cannot locate executable for pid {pid}")
}

fn config_arg(cmdline: &[u8]) -> Option<String> {
    let args: Vec<String> = cmdline
        .split(|&b| b == 0)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect();
    args.iter()
        .enumerate()
        .find_map(|(i, arg)| match arg.as_str() {
            "-c" | "--config" | "-config" => args.get(i + 1).cloned(),
            other => other
                .strip_prefix("-c=")
                .or_else(|| other.strip_prefix("--config="))
                .map(str::to_owned),
        })
}

fn strip_comment(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with("//") {
        ""
    } else {
        line
    }
}

fn parse_include_line(line: &str) -> Option<&str> {
    let rest = strip_comment(line).strip_prefix("include")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let path = rest.trim().trim_end_matches(';').trim_matches(['"', '\'']);
    (!path.is_empty()).then_some(path)
}

fn find_auth_include(main_text: &str) -> Option<String> {
    let includes: Vec<&str> = main_text.lines().filter_map(parse_include_line).collect();
    if let Some(auth) = includes
        .iter()
        .find(|path| Path::new(path).file_name() == Some(OsStr::new("nats-auth.conf")))
    {
        return Some((*auth).to_owned());
    }
    if includes.len() == 1 {
        return Some(includes[0].to_owned());
    }
    None
}

fn resolve_include(main_dir: &Path, include: &str) -> PathBuf {
    // nats-server joins include paths relative to the including file's directory.
    main_dir.join(include.trim_start_matches('/'))
}

fn parse_proc_environ(bytes: &[u8]) -> Vec<(OsString, OsString)> {
    bytes
        .split(|&b| b == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| {
            let eq = entry.iter().position(|&b| b == b'=')?;
            let key = OsStr::from_bytes(&entry[..eq]).to_os_string();
            let val = OsStr::from_bytes(&entry[eq + 1..]).to_os_string();
            Some((key, val))
        })
        .collect()
}

async fn unit_main_pid(unit: &str) -> Option<u32> {
    let output = systemctl(&["show", "--property=MainPID", "--value", unit])
        .await
        .ok()?;
    std::str::from_utf8(&output)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|&pid| pid != 0)
}

async fn systemctl(args: &[&str]) -> Result<Vec<u8>> {
    let mut command = Command::new("systemctl");
    command.arg("--no-ask-password").args(args);
    let output = timeout(
        SYSTEMCTL_TIMEOUT,
        command.stdin(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .context("systemctl command timed out")??;
    ensure!(
        output.status.success(),
        "systemctl {} failed ({}): {}",
        args[0],
        output.status,
        orbit_redact::redact_credentials(String::from_utf8_lossy(&output.stderr).trim())
    );
    Ok(output.stdout)
}

struct SystemBroker {
    new_binary: PathBuf,
    /// The running Gateway's environment.
    env: Vec<(OsString, OsString)>,
    database: PathBuf,
    broker: LocalBroker,
}

fn file_sha256_if_present(path: &Path) -> Result<Option<[u8; 32]>> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).with_context(|| format!("hash {}", path.display()))?;
    Ok(Some(hasher.finalize().into()))
}

fn env_value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsStr> {
    env.iter()
        .rev()
        .find(|(key, _)| key == OsStr::new(name))
        .map(|(_, val)| val.as_os_str())
}

fn env_pem_path(env: &[(OsString, OsString)]) -> Option<PathBuf> {
    env_value(env, "ORBIT_NATS_WS_PEM")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from)
}

impl BrokerHost for SystemBroker {
    async fn render(&mut self) -> Result<Rendered> {
        let pem_path = env_pem_path(&self.env);
        let pem_before = pem_path
            .as_deref()
            .map(file_sha256_if_present)
            .transpose()?
            .flatten();
        let mut command = Command::new(&self.new_binary);
        command
            .arg("nats-config")
            .env_clear()
            .envs(self.env.iter().map(|(key, val)| (key, val)))
            .env("ORBIT_DB", &self.database)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = timeout(COMMAND_TIMEOUT, command.output())
            .await
            .context("nats-config timed out")??;
        ensure!(
            output.status.success(),
            "nats-config failed ({}): {}",
            output.status,
            orbit_redact::redact_credentials(String::from_utf8_lossy(&output.stderr).trim())
        );
        let pem_after = pem_path
            .as_deref()
            .map(file_sha256_if_present)
            .transpose()?
            .flatten();
        Ok(Rendered {
            auth: output.stdout,
            pem_changed: pem_before != pem_after,
        })
    }

    async fn validate(&mut self, main_config: &Path) -> Result<()> {
        let mut command = Command::new(&self.broker.binary);
        command
            .args(["-t", "-c"])
            .arg(main_config)
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let output = timeout(COMMAND_TIMEOUT, command.output())
            .await
            .context("nats-server -t timed out")??;
        ensure!(
            output.status.success(),
            "nats-server -t failed ({}): {}",
            output.status,
            orbit_redact::redact_credentials(String::from_utf8_lossy(&output.stderr).trim())
        );
        Ok(())
    }

    async fn reload(&mut self) -> Result<()> {
        let can_reload = systemctl(&["show", "--property=CanReload", "--value", &self.broker.unit])
            .await
            .ok()
            .and_then(|out| String::from_utf8(out).ok())
            .is_some_and(|val| val.trim() == "yes");
        if can_reload {
            systemctl(&["reload", &self.broker.unit]).await?;
        } else {
            systemctl(&[
                "kill",
                "--kill-whom=main",
                "--signal=SIGHUP",
                &self.broker.unit,
            ])
            .await?;
        }
        Ok(())
    }

    async fn restart(&mut self) -> Result<()> {
        systemctl(&["restart", &self.broker.unit]).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    struct FakeBroker {
        rendered: Vec<u8>,
        pem_swap: Option<(PathBuf, Vec<u8>)>,
        validate_error: Option<String>,
        reload_error: Option<String>,
        restart_error: Option<String>,
        events: Vec<String>,
        validated_auth: Option<Vec<u8>>,
        validated_main: Option<String>,
    }

    impl FakeBroker {
        fn new(rendered: impl Into<Vec<u8>>) -> Self {
            Self {
                rendered: rendered.into(),
                pem_swap: None,
                validate_error: None,
                reload_error: None,
                restart_error: None,
                events: Vec::new(),
                validated_auth: None,
                validated_main: None,
            }
        }
    }

    impl BrokerHost for FakeBroker {
        async fn render(&mut self) -> Result<Rendered> {
            self.events.push("render".into());
            let pem_changed = if let Some((path, new_bytes)) = &self.pem_swap {
                let before = file_sha256_if_present(path)?;
                fs::write(path, new_bytes)?;
                let after = file_sha256_if_present(path)?;
                before != after
            } else {
                false
            };
            Ok(Rendered {
                auth: self.rendered.clone(),
                pem_changed,
            })
        }

        async fn validate(&mut self, main_config: &Path) -> Result<()> {
            self.events.push("validate".into());
            self.validated_main = Some(fs::read_to_string(main_config)?);
            self.validated_auth = Some(fs::read(
                main_config.parent().unwrap().join("nats-auth.conf"),
            )?);
            if let Some(err) = &self.validate_error {
                anyhow::bail!("{err}");
            }
            Ok(())
        }

        async fn reload(&mut self) -> Result<()> {
            self.events.push("reload".into());
            if let Some(err) = &self.reload_error {
                anyhow::bail!("{err}");
            }
            Ok(())
        }

        async fn restart(&mut self) -> Result<()> {
            self.events.push("restart".into());
            self.restart_error
                .take()
                .map_or(Ok(()), |err| anyhow::bail!("{err}"))
        }
    }

    fn setup_files(dir: &Path, auth: &str) -> (PathBuf, PathBuf) {
        let main = dir.join("nats.conf");
        let auth_path = dir.join("nats-auth.conf");
        fs::write(
            &main,
            "server_name: hub\nlisten: 10.0.0.1:4222\njetstream { store_dir: \"/var/lib/nats\", max_file_store: 4T }\ninclude nats-auth.conf\n",
        )
        .unwrap();
        fs::write(&auth_path, auth).unwrap();
        fs::set_permissions(&auth_path, fs::Permissions::from_mode(0o640)).unwrap();
        (main, auth_path)
    }

    #[tokio::test]
    async fn unchanged_config_does_not_write_or_reload() {
        let dir = tempfile::tempdir().unwrap();
        let live = "ping_interval: 20s\nping_max: 2\n";
        let (main, auth) = setup_files(dir.path(), live);
        let before_ino = fs::metadata(&auth).unwrap().ino();
        let mut host = FakeBroker::new(live);

        let outcome = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Unchanged);
        assert_eq!(host.events, ["render"]);
        assert_eq!(fs::metadata(&auth).unwrap().ino(), before_ino);
        assert_eq!(fs::read_to_string(&auth).unwrap(), live);
    }

    #[tokio::test]
    async fn changed_config_validates_writes_atomically_preserving_mode_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let old = "system_account: SYS\n";
        let new = "ping_interval: 20s\nping_max: 2\nsystem_account: SYS\n";
        let (main, auth) = setup_files(dir.path(), old);
        fs::set_permissions(&auth, fs::Permissions::from_mode(0o640)).unwrap();
        let before_ino = fs::metadata(&auth).unwrap().ino();
        let mut host = FakeBroker::new(new);

        let outcome = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Updated);
        assert_eq!(host.events, ["render", "validate", "reload"]);
        assert_eq!(host.validated_auth.as_deref(), Some(new.as_bytes()));
        assert!(
            host.validated_main
                .as_deref()
                .unwrap()
                .contains("include \"nats-auth.conf\"")
        );
        assert_eq!(fs::read_to_string(&auth).unwrap(), new);
        let meta = fs::metadata(&auth).unwrap();
        assert_ne!(meta.ino(), before_ino, "atomic rename replaces the inode");
        assert_eq!(meta.mode() & 0o777, 0o640);
    }

    #[tokio::test]
    async fn validation_failure_leaves_live_file_untouched_and_does_not_reload() {
        let dir = tempfile::tempdir().unwrap();
        let old = "system_account: SYS\n";
        let bad = "bogus_directive: yes\n";
        let (main, auth) = setup_files(dir.path(), old);
        let before_ino = fs::metadata(&auth).unwrap().ino();
        let mut host = FakeBroker::new(bad);
        host.validate_error = Some("unknown field bogus_directive".into());

        let err = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("unknown field bogus_directive"));
        assert_eq!(host.events, ["render", "validate"]);
        assert_eq!(fs::metadata(&auth).unwrap().ino(), before_ino);
        assert_eq!(fs::read_to_string(&auth).unwrap(), old);
    }

    #[tokio::test]
    async fn reload_failure_keeps_the_validated_file_in_place_and_fails() {
        let dir = tempfile::tempdir().unwrap();
        let old = "system_account: SYS\n";
        let new = "ping_interval: 20s\nsystem_account: SYS\n";
        let (main, auth) = setup_files(dir.path(), old);
        let mut host = FakeBroker::new(new);
        host.reload_error = Some("systemctl reload failed".into());

        let err = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("systemctl reload failed"));
        assert_eq!(host.events, ["render", "validate", "reload"]);
        assert_eq!(fs::read_to_string(&auth).unwrap(), new);
    }

    #[tokio::test]
    async fn renewed_pem_with_identical_auth_validates_and_reloads_without_rewriting_auth() {
        let dir = tempfile::tempdir().unwrap();
        let pem = dir.path().join("realtime.pem");
        fs::write(&pem, b"old-leaf-pem").unwrap();
        let live = format!(
            "system_account: SYS\nwebsocket {{ tls {{ cert_file: \"{}\", key_file: \"{}\" }} }}\n",
            pem.display(),
            pem.display()
        );
        let (main, auth) = setup_files(dir.path(), &live);
        let before_ino = fs::metadata(&auth).unwrap().ino();
        let mut host = FakeBroker::new(live.clone());
        host.pem_swap = Some((pem.clone(), b"renewed-leaf-pem".to_vec()));

        let outcome = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Updated);
        assert_eq!(host.events, ["render", "validate", "reload"]);
        assert_eq!(
            fs::metadata(&auth).unwrap().ino(),
            before_ino,
            "unchanged auth file must not be rewritten"
        );
        assert_eq!(fs::read_to_string(&auth).unwrap(), live);
        assert_eq!(fs::read(&pem).unwrap(), b"renewed-leaf-pem");
    }

    /// `nats-server` rejects the whole reload when the callout's users change, so the rotation of the Hub's user
    /// restarts the broker, and a restart that fails brings the previous config back.
    #[tokio::test]
    async fn other_callout_users_restart_the_broker_and_a_failed_restart_restores_it() {
        let keys =
            nats_auth::Keys::from_seed(hub_env(1, "nats://127.0.0.1:4222")[0].1.to_str().unwrap())
                .unwrap();
        let render = |phase| orbit_proto::nats::authorization(&keys.authorization_in(phase));
        let (legacy, both, hub) = (
            render(Phase::Legacy),
            render(Phase::Admitted),
            render(Phase::Retired),
        );
        let dir = tempfile::tempdir().unwrap();
        let (main, auth) = setup_files(dir.path(), &legacy);

        let mut host = FakeBroker::new(both.clone());
        host.restart_error = Some("the unit failed".into());
        let err = apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("the unit failed"), "{err:#}");
        assert_eq!(host.events, ["render", "validate", "restart", "restart"]);
        assert_eq!(fs::read_to_string(&auth).unwrap(), legacy);

        for next in [both, hub] {
            let mut host = FakeBroker::new(next.clone());
            apply(&main, &auth, "nats-auth.conf", &mut host)
                .await
                .unwrap();
            assert_eq!(host.events, ["render", "validate", "restart"]);
            assert_eq!(fs::read_to_string(&auth).unwrap(), next);
            // The broker stays this Hub's own at every step of the rotation.
            let owner = BrokerOwner::Hub;
            let keys = keys.authorization_in(Phase::Admitted);
            assert!(HubIdentity { owner, keys }.admitted_by(&next));
        }
    }

    /// A broker's own config without a storage limit gets it and restarts, once; a failed restart restores both files.
    #[tokio::test]
    async fn a_main_config_without_a_store_limit_gets_it_and_restarts_the_broker_once() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = ("ping_max: 3\n", "ping_max: 2\n");
        let (main, auth) = setup_files(dir.path(), old);
        let unlimited = "listen: 10.0.0.1:4222\n# jetstream {\njetstream {\n  store_dir: \"/var/lib/nats\"\n}\ninclude nats-auth.conf\n";
        fs::write(&main, unlimited).unwrap();
        fs::set_permissions(&main, fs::Permissions::from_mode(0o640)).unwrap();

        let mut host = FakeBroker::new(new);
        host.restart_error = Some("the unit failed".into());
        apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap_err();
        assert_eq!(host.events, ["render", "validate", "restart", "restart"]);
        assert_eq!(fs::read_to_string(&main).unwrap(), unlimited);
        assert_eq!(fs::read_to_string(&auth).unwrap(), old);

        let mut host = FakeBroker::new(new);
        apply(&main, &auth, "nats-auth.conf", &mut host)
            .await
            .unwrap();
        assert_eq!(host.events, ["render", "validate", "restart"]);
        let limited = "listen: 10.0.0.1:4222\n# jetstream {\njetstream {\n  max_file_store: 4T\n  store_dir: \"/var/lib/nats\"\n}\ninclude nats-auth.conf\n";
        assert_eq!(fs::read_to_string(&main).unwrap(), limited);
        assert_eq!(fs::metadata(&main).unwrap().mode() & 0o777, 0o640);
        assert!(host.validated_main.unwrap().contains("max_file_store: 4T"));

        let mut host = FakeBroker::new(new);
        let outcome = apply(&main, &auth, "nats-auth.conf", &mut host).await;
        assert_eq!(outcome.unwrap(), Outcome::Unchanged);
        assert_eq!(host.events, ["render"]);
    }

    #[test]
    fn the_store_limit_goes_into_any_jetstream_block_but_never_over_another_value() {
        assert_eq!(
            with_store_limit("jetstream: { store_dir: \"/js\" }\n")
                .unwrap()
                .unwrap(),
            "jetstream: {\n  max_file_store: 4T\n store_dir: \"/js\" }\n"
        );
        for (text, why) in [
            ("jetstream { max_file_store: 200G }\n", "is 200G"),
            ("jetstream: enabled\n", "no `jetstream {` block"),
        ] {
            let error = with_store_limit(text).unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }

    /// A Hub's environment with a synthetic seed of `byte`s.
    fn hub_env(byte: u8, nats_url: &str) -> Vec<(OsString, OsString)> {
        use base64::Engine as _;
        let seed = base64::engine::general_purpose::STANDARD.encode([byte; 32]);
        [
            ("ORBIT_NATS_SEED", format!("base64:{seed}")),
            ("ORBIT_NATS_URL", nats_url.to_owned()),
        ]
        .map(|(key, val)| (key.into(), val.into()))
        .to_vec()
    }

    fn broker_in(dir: &Path, unit: &str, hub: &HubIdentity) -> LocalBroker {
        fs::create_dir(dir).unwrap();
        let live = orbit_proto::nats::authorization(&hub.keys);
        let (main_config, auth_config) = setup_files(dir, &live);
        LocalBroker {
            unit: unit.into(),
            binary: "/usr/bin/nats-server".into(),
            main_config,
            auth_config,
            auth_include: "nats-auth.conf".into(),
        }
    }

    /// `orbit` serves the stock broker unit on a host where `orbit-alt` runs a second Hub.
    #[tokio::test]
    async fn a_coexisting_hub_never_writes_or_reloads_the_other_fleets_broker() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("orbit-alt.db");
        let orbit = HubIdentity::read(&hub_env(1, "nats://127.0.0.1:4222"), &database).unwrap();
        let stock = broker_in(&dir.path().join("orbit"), "orbit-nats.service", &orbit);
        let live = fs::read(&stock.auth_config).unwrap();
        let inode = fs::metadata(&stock.auth_config).unwrap().ino();
        let untouched = || {
            assert_eq!(fs::read(&stock.auth_config).unwrap(), live);
            assert_eq!(fs::metadata(&stock.auth_config).unwrap().ino(), inode);
        };

        // The external broker is named only in the environment, so the owner reads `Hub`.
        let env = hub_env(2, "nats://10.44.0.9:4222");
        let alt = HubIdentity::read(&env, &database).unwrap();
        assert_eq!(alt.owner, BrokerOwner::Hub);
        let result = apply_to_own(&alt, vec![Ok(stock.clone())], false, |_| -> FakeBroker {
            panic!("the other fleet's broker must not be rendered for")
        })
        .await
        .unwrap();
        assert_eq!(result, None);
        untouched();

        // The external broker is recorded, as after an adoption or a relocation.
        let conn = rusqlite::Connection::open(&database).unwrap();
        conn.execute_batch(orbit_hub_core::db::broker::CREATE_TABLE)
            .unwrap();
        conn.execute(
            "INSERT INTO hub_broker_settings (id, owner, hub_url, agent_url, updated_at)
             VALUES (1, 'external', 'nats://10.44.0.9:4222', 'nats://10.44.0.9:4222', 't')",
            [],
        )
        .unwrap();
        drop(conn);
        let recorded = HubIdentity::read(&env, &database).unwrap();
        assert_eq!(recorded.owner, BrokerOwner::External);
        // Not even a broker that admits this Hub's keys is touched then.
        let old = broker_in(&dir.path().join("old"), "nats-server.service", &alt);
        assert_eq!(
            own_broker(&recorded, vec![Ok(stock.clone()), Ok(old)]).unwrap(),
            None
        );
        untouched();
    }

    #[tokio::test]
    async fn a_hub_updates_its_own_broker_beside_another_fleets() {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("missing.db");
        let read =
            |byte| HubIdentity::read(&hub_env(byte, "nats://127.0.0.1:4222"), &database).unwrap();
        let (orbit, alt) = (read(1), read(2));
        let stock = broker_in(&dir.path().join("orbit"), "orbit-nats.service", &orbit);
        let own = broker_in(&dir.path().join("alt"), "nats-server.service", &alt);
        let live = fs::read(&stock.auth_config).unwrap();
        // One broker that cannot be inspected does not hide this Hub's own.
        let brokers = || vec![Err(anyhow::anyhow!("no -c argument")), Ok(stock.clone())];
        let found = brokers().into_iter().chain([Ok(own.clone())]).collect();
        let result = apply_to_own(&alt, found, false, |broker| {
            assert_eq!(broker, own);
            FakeBroker::new("ping_max: 2\n")
        })
        .await
        .unwrap();
        assert_eq!(result, Some(Outcome::Updated));
        assert_eq!(fs::read(&own.auth_config).unwrap(), b"ping_max: 2\n");
        assert_eq!(fs::read(&stock.auth_config).unwrap(), live);

        assert!(own_broker(&alt, brokers()).is_err(), "it may be this Hub's");

        // A key that only a comment names admits nobody.
        let commented: String = orbit_proto::nats::authorization(&alt.keys)
            .lines()
            .map(|line| format!("# {line}\n"))
            .collect();
        assert!(!alt.admitted_by(&commented));
    }

    #[test]
    fn finds_auth_include_and_ignores_comments() {
        assert_eq!(
            find_auth_include(
                "# include wrong.conf\nlisten: 10.0.0.1:4222\ninclude nats-auth.conf\n"
            ),
            Some("nats-auth.conf".into())
        );
        assert_eq!(
            find_auth_include("include \"other.conf\"\ninclude 'nats-auth.conf';\n"),
            Some("nats-auth.conf".into())
        );
        assert_eq!(find_auth_include("listen: 10.0.0.1:4222\n"), None);
    }

    #[test]
    fn parses_proc_environ_preserving_equals_in_values() {
        let raw = b"ORBIT_NATS_SEED=base64:abc==\0APP_KEY=base64:xyz=\0ORBIT_DB=/var/lib/orbit/gateway.db\0";
        let parsed = parse_proc_environ(raw);
        assert_eq!(
            parsed,
            vec![
                (
                    OsString::from("ORBIT_NATS_SEED"),
                    OsString::from("base64:abc==")
                ),
                (OsString::from("APP_KEY"), OsString::from("base64:xyz=")),
                (
                    OsString::from("ORBIT_DB"),
                    OsString::from("/var/lib/orbit/gateway.db"),
                ),
            ]
        );
    }
}
