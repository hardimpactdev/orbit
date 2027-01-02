//! Sealed orders for the launchd-managed macOS node exporter.

use std::{
    env, fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _, lchown},
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
    thread,
    time::Duration,
};

use orbit_proto::{
    ActionError,
    metrics::{ExporterConverge, ExporterConverged},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{context::MacContext, host};

const FORMULA: &str = "node_exporter";
const HOMEBREW_LABEL: &str = "homebrew.mxcl.node_exporter";
const LABEL: &str = "dev.hardimpact.orbit.node-exporter";
const ASSOCIATED_BUNDLE_ID: &str = "dev.hardimpact.orbit.agent";
const PLIST: &str = "dev.hardimpact.orbit.node-exporter.plist";
const STDOUT_LOG: &str = "node-exporter.log";
const STDERR_LOG: &str = "node-exporter.err.log";
const PLIST_MODE: u32 = 0o644;
const LOG_DIR_MODE: u32 = 0o755;
const UNLOAD_POLL_ATTEMPTS: usize = 10;
const UNLOAD_POLL_DELAY: Duration = Duration::from_millis(150);
const BOOTSTRAP_ATTEMPTS: usize = 5;
const BOOTSTRAP_RETRY_DELAY: Duration = Duration::from_millis(200);
static EXPORTER: Mutex<()> = Mutex::new(());

pub(super) fn converge(ctx: &MacContext, params: &Value) -> Result<Value, ActionError> {
    let input = ExporterConverge::deserialize(params).map_err(invalid)?;
    if input.port == 0 || input.wireguard_ip.is_unspecified() {
        return Err(invalid(
            "provide a WireGuard IPv4 address and a nonzero port",
        ));
    }

    let _guard = EXPORTER.lock().expect("metrics exporter lock poisoned");
    let service = Service::local()?;
    let primary_user = ctx.primary_user.as_deref();
    let user = if host::is_root() {
        Some(host::primary_account(primary_user).map_err(invalid)?)
    } else {
        None
    };

    let binary = match find_exporter(primary_user) {
        Some(binary) => binary,
        None => {
            host::install_tool(primary_user, "brew", FORMULA)
                .map_err(|err| failed(format!("install Homebrew {FORMULA}: {err}")))?;
            find_exporter(primary_user)
                .ok_or_else(|| failed(format!("{FORMULA} binary missing after Homebrew install")))?
        }
    };
    let primary_uid = user.as_ref().map(|account| account.uid);
    stop_homebrew_service(primary_user, primary_uid)?;

    // launchd drops privileges to UserName before opening StandardOutPath/StandardErrorPath on
    // modern macOS, so the system LaunchDaemon needs an exporter-owned subdirectory under
    // /Library/Logs/Orbit while /Library/Logs/Orbit itself remains root-owned.
    let logs = if host::is_root() {
        Path::new("/Library/Logs/Orbit/node-exporter")
    } else {
        Path::new(&ctx.state_dir)
    };
    let owner = user.as_ref().map(|u| (u.uid, u.gid));
    prepare_log_dir(logs, owner)
        .map_err(|err| failed(format!("prepare exporter log directory: {err}")))?;
    let plist = plist_contents(
        &input,
        &binary,
        logs,
        user.as_ref().map(|u| u.name.as_str()),
    );
    service.apply(&plist)?;
    Ok(json!(ExporterConverged {
        docker_available: false,
        caddy_metrics_configured: false,
    }))
}

pub(super) fn remove(params: &Value) -> Result<Value, ActionError> {
    if !params.as_object().is_some_and(serde_json::Map::is_empty) {
        return Err(invalid("provide an empty exporter removal object"));
    }

    let _guard = EXPORTER.lock().expect("metrics exporter lock poisoned");
    Service::local()?.remove()?;
    Ok(json!({}))
}

/// Stops and removes the Orbit-managed exporter job, if any. `node.remove` runs it before the agent stops.
pub(super) fn teardown() -> Result<(), ActionError> {
    let _guard = EXPORTER.lock().expect("metrics exporter lock poisoned");
    Service::local()?.remove()
}

fn invalid(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("validation.failed", error)
}

fn failed(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("metrics.exporter_action_failed", error)
}

fn find_exporter(primary_user: Option<&str>) -> Option<String> {
    host::run_output(host::brew_read_command(primary_user, &["--prefix"]).ok()?)
        .ok()
        .map(|prefix| Path::new(prefix.trim()).join("opt/node_exporter/bin/node_exporter"))
        .filter(|path| path.is_absolute() && path.is_file())
        .and_then(|path| path.into_os_string().into_string().ok())
        .or_else(|| host::find_program_for_user(primary_user, FORMULA))
}

fn homebrew_service_targets(
    is_root: bool,
    effective_uid: u32,
    primary_uid: Option<u32>,
) -> Vec<String> {
    let mut targets = Vec::with_capacity(3);
    if is_root {
        targets.push(format!("system/{HOMEBREW_LABEL}"));
        if let Some(uid) = primary_uid {
            targets.push(format!("gui/{uid}/{HOMEBREW_LABEL}"));
            targets.push(format!("user/{uid}/{HOMEBREW_LABEL}"));
        }
    } else {
        targets.push(format!("gui/{effective_uid}/{HOMEBREW_LABEL}"));
        targets.push(format!("user/{effective_uid}/{HOMEBREW_LABEL}"));
    }
    targets
}

fn stop_homebrew_service(
    primary_user: Option<&str>,
    primary_uid: Option<u32>,
) -> Result<(), ActionError> {
    // Let Homebrew remove its LaunchAgent/LaunchDaemon plist so it does not return on reboot.
    let _ = host::run_output(
        host::user_command(primary_user, "brew", &["services", "stop", FORMULA])
            .map_err(invalid)?,
    );
    for target in homebrew_service_targets(host::is_root(), host::effective_uid(), primary_uid) {
        if !launchd_loaded(&target) {
            continue;
        }
        let _ = launchctl("bootout").arg(&target).output();
        if !wait_launchd_unloaded(&target) {
            return Err(failed(format!(
                "Homebrew {FORMULA} service ({target}) is still loaded after stop"
            )));
        }
    }
    Ok(())
}

fn prepare_log_dir(logs: &Path, owner: Option<(u32, u32)>) -> io::Result<()> {
    if let Some((uid, gid)) = owner {
        if let Some(parent) = logs.parent() {
            fs::create_dir_all(parent)?;
            let parent_meta = fs::symlink_metadata(parent)?;
            if !parent_meta.is_dir() || parent_meta.uid() != 0 || parent_meta.mode() & 0o022 != 0 {
                return Err(io::Error::other(
                    "expected a root-owned, non-writable directory above exporter logs",
                ));
            }
        }
        match fs::create_dir(logs) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
        if !fs::symlink_metadata(logs)?.is_dir() {
            return Err(io::Error::other(
                "expected a real directory for exporter logs",
            ));
        }
        fs::set_permissions(logs, fs::Permissions::from_mode(LOG_DIR_MODE))?;
        lchown(logs, Some(uid), Some(gid))?;
    } else {
        fs::create_dir_all(logs)?;
        if !fs::symlink_metadata(logs)?.is_dir() {
            return Err(io::Error::other(
                "expected a real directory for exporter logs",
            ));
        }
    }
    for name in [STDOUT_LOG, STDERR_LOG] {
        sanitize_log_file(&logs.join(name), owner.map(|(uid, _)| uid))?;
    }
    Ok(())
}

/// Validates an existing exporter log file without ever changing its ownership as root.
///
/// In root mode the exporter user owns the log directory, so calling `lchown` on an existing
/// file would let a hard link turn root-owned files over to the exporter user. Instead, unlink
/// any hard-linked or differently owned regular file so launchd creates a fresh file as the user.
fn sanitize_log_file(path: &Path, expected_uid: Option<u32>) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            if let Some(uid) = expected_uid
                && (metadata.uid() != uid || metadata.nlink() != 1)
            {
                fs::remove_file(path)?;
            }
            Ok(())
        }
        Ok(_) => Err(io::Error::other(format!(
            "expected a regular exporter log file at {}",
            path.display()
        ))),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

struct Service {
    domain: String,
    plist: PathBuf,
}

impl Service {
    fn local() -> Result<Self, ActionError> {
        if host::is_root() {
            return Ok(Self {
                domain: "system".into(),
                plist: Path::new("/Library/LaunchDaemons").join(PLIST),
            });
        }
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| failed("an absolute HOME is required for the exporter LaunchAgent"))?;
        let uid = host::effective_uid();
        Ok(Self {
            domain: format!("gui/{uid}"),
            plist: home.join("Library/LaunchAgents").join(PLIST),
        })
    }

    fn apply(&self, plist: &str) -> Result<(), ActionError> {
        let changed = write_plist(&self.plist, plist.as_bytes())
            .map_err(|err| failed(format!("write {}: {err}", self.plist.display())))?;
        let target = format!("{}/{LABEL}", self.domain);
        if !changed
            && launchctl("print").arg(&target).output().is_ok_and(|out| {
                out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .any(|line| line.trim() == "state = running")
            })
        {
            return Ok(());
        }

        let _ = launchctl("bootout").arg(&target).output();
        let _ = wait_launchd_unloaded(&target);
        bootstrap_with_retry(&self.domain, &self.plist, &target)?;
        // RunAtLoad starts the job. KeepAlive lets it retry if WireGuard is still coming up.
        let mut print = launchctl("print");
        print.arg(&target);
        host::run_output(print)
            .map_err(|err| failed(format!("verify launchd job {target}: {err}")))?;
        Ok(())
    }

    fn remove(&self) -> Result<(), ActionError> {
        let file = |err| failed(format!("remove {}: {err}", self.plist.display()));
        if plist_metadata(&self.plist).map_err(file)?.is_some() {
            let _ = launchctl("bootout")
                .arg(format!("{}/{LABEL}", self.domain))
                .output();
            fs::remove_file(&self.plist).map_err(file)?;
        }
        Ok(())
    }
}

fn launchd_loaded(target: &str) -> bool {
    launchctl("print")
        .arg(target)
        .output()
        .is_ok_and(|out| out.status.success())
}

fn wait_launchd_unloaded(target: &str) -> bool {
    for attempt in 0..UNLOAD_POLL_ATTEMPTS {
        if !launchd_loaded(target) {
            return true;
        }
        if attempt + 1 < UNLOAD_POLL_ATTEMPTS {
            thread::sleep(UNLOAD_POLL_DELAY);
        }
    }
    !launchd_loaded(target)
}

fn bootstrap_with_retry(domain: &str, plist: &Path, target: &str) -> Result<(), ActionError> {
    let mut last_err = None;
    for attempt in 0..BOOTSTRAP_ATTEMPTS {
        let mut bootstrap = launchctl("bootstrap");
        bootstrap.arg(domain).arg(plist);
        match host::run_output(bootstrap) {
            Ok(_) => return Ok(()),
            Err(err) => {
                last_err = Some(err);
                if attempt + 1 < BOOTSTRAP_ATTEMPTS {
                    thread::sleep(BOOTSTRAP_RETRY_DELAY);
                }
            }
        }
    }
    Err(failed(format!(
        "launchctl bootstrap {target}: {}",
        last_err.unwrap_or_else(|| "unknown error".into())
    )))
}

fn launchctl(action: &str) -> Command {
    let mut command = Command::new("/bin/launchctl");
    command.arg(action);
    command
}

fn plist_metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(io::Error::other("expected a regular plist file")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn write_plist(path: &Path, contents: &[u8]) -> io::Result<bool> {
    if let Some(metadata) = plist_metadata(path)?
        && metadata.mode() & 0o7777 == PLIST_MODE
        && (!host::is_root() || metadata.uid() == 0)
        && fs::read(path)? == contents
    {
        return Ok(false);
    }
    let parent = path
        .parent()
        .expect("exporter plist lives in a launchd directory");
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(contents)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(PLIST_MODE))?;
    temp.persist(path)?;
    Ok(true)
}

fn plist_contents(
    input: &ExporterConverge,
    binary: &str,
    logs: &Path,
    user: Option<&str>,
) -> String {
    let binary = xml_escape(binary);
    let bind = format!("--web.listen-address={}:{}", input.wireguard_ip, input.port);
    let stdout = xml_escape(&logs.join(STDOUT_LOG).to_string_lossy());
    let stderr = xml_escape(&logs.join(STDERR_LOG).to_string_lossy());
    let user = user.map_or_else(String::new, |user| {
        format!(
            "  <key>UserName</key><string>{}</string>\n",
            xml_escape(user)
        )
    });
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>AssociatedBundleIdentifiers</key>
  <array>
    <string>{ASSOCIATED_BUNDLE_ID}</string>
  </array>
  <key>ProgramArguments</key>
  <array>
    <string>{binary}</string>
    <string>{bind}</string>
  </array>
{user}  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>5</integer>
  <key>StandardOutPath</key><string>{stdout}</string>
  <key>StandardErrorPath</key><string>{stderr}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(value: &str) -> String {
    let mut escaped = String::new();
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macos::orders::dispatch_order;
    use orbit_proto::action;
    use std::os::unix::fs::symlink;

    #[test]
    fn plist_binds_only_wireguard_and_retries_with_launchd() {
        let input =
            serde_json::from_value(json!({"wireguard_ip": "10.44.0.8", "port": 9123})).unwrap();
        let binary = "/some <brew> & \"user's\"/bin/node_exporter";
        let system = plist_contents(
            &input,
            binary,
            Path::new("/Library/Logs/Orbit/node-exporter"),
            Some("nick"),
        );
        assert!(
            system.contains("<key>Label</key><string>dev.hardimpact.orbit.node-exporter</string>")
        );
        assert!(system.contains(
            "<key>AssociatedBundleIdentifiers</key>\n  <array>\n    <string>dev.hardimpact.orbit.agent</string>\n  </array>"
        ));
        assert!(
            system.contains("/some &lt;brew&gt; &amp; &quot;user&apos;s&quot;/bin/node_exporter")
        );
        assert!(system.contains("<string>--web.listen-address=10.44.0.8:9123</string>"));
        assert!(system.contains("<key>RunAtLoad</key><true/>"));
        assert!(system.contains("<key>KeepAlive</key><true/>"));
        assert!(system.contains("<key>ThrottleInterval</key><integer>5</integer>"));
        assert!(system.contains("<key>UserName</key><string>nick</string>"));
        assert!(system.contains("/Library/Logs/Orbit/node-exporter/node-exporter.log"));

        let user = plist_contents(&input, binary, Path::new("/state & logs"), None);
        assert!(!user.contains("<key>UserName</key>"));
        assert!(user.contains(
            "<key>AssociatedBundleIdentifiers</key>\n  <array>\n    <string>dev.hardimpact.orbit.agent</string>\n  </array>"
        ));
        assert!(user.contains("/state &amp; logs/node-exporter.err.log"));
    }

    #[test]
    fn plist_writes_only_changes_and_refuses_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let plist = dir.path().join("LaunchAgents").join(PLIST);
        assert!(write_plist(&plist, b"one").unwrap());
        assert_eq!(fs::metadata(&plist).unwrap().mode() & 0o7777, PLIST_MODE);
        assert!(!write_plist(&plist, b"one").unwrap());
        assert!(write_plist(&plist, b"two").unwrap());
        assert_eq!(fs::read(&plist).unwrap(), b"two");

        let target = dir.path().join("unrelated.plist");
        fs::write(&target, b"unrelated").unwrap();
        fs::remove_file(&plist).unwrap();
        symlink(&target, &plist).unwrap();
        assert!(write_plist(&plist, b"three").is_err());
        let service = Service {
            domain: "test".into(),
            plist,
        };
        assert!(service.remove().is_err());
        assert_eq!(fs::read(&target).unwrap(), b"unrelated");

        fs::remove_file(&service.plist).unwrap();
        service.remove().unwrap();
    }

    #[test]
    fn log_dir_preserves_user_mode_and_refuses_symlinks_and_unlinks_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let real_parent = dir.path().join("real-parent");
        fs::create_dir(&real_parent).unwrap();
        let symlink_parent = dir.path().join("symlink-parent");
        symlink(&real_parent, &symlink_parent).unwrap();

        let logs = symlink_parent.join("state");
        fs::create_dir(&logs).unwrap();
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o700)).unwrap();
        prepare_log_dir(&logs, None).unwrap();
        assert_eq!(fs::metadata(&logs).unwrap().mode() & 0o7777, 0o700);

        let target = dir.path().join("unrelated.log");
        fs::write(&target, b"keep").unwrap();
        symlink(&target, logs.join(STDOUT_LOG)).unwrap();
        assert!(prepare_log_dir(&logs, None).is_err());
        fs::remove_file(logs.join(STDOUT_LOG)).unwrap();

        // A hard-linked log file in root mode must be unlinked, never chowned.
        let hard = logs.join(STDOUT_LOG);
        fs::hard_link(&target, &hard).unwrap();
        assert_eq!(fs::symlink_metadata(&target).unwrap().nlink(), 2);
        let uid = fs::symlink_metadata(&target).unwrap().uid();
        sanitize_log_file(&hard, Some(uid)).unwrap();
        assert!(!hard.exists());
        assert_eq!(fs::symlink_metadata(&target).unwrap().nlink(), 1);
        assert_eq!(fs::read(&target).unwrap(), b"keep");

        // A regular file owned by another uid is unlinked rather than chowned.
        let wrong_owner = logs.join(STDERR_LOG);
        fs::write(&wrong_owner, b"old").unwrap();
        sanitize_log_file(&wrong_owner, Some(uid.wrapping_add(1))).unwrap();
        assert!(!wrong_owner.exists());

        // A single-link regular file owned by the expected uid is left alone.
        fs::write(&wrong_owner, b"mine").unwrap();
        sanitize_log_file(&wrong_owner, Some(uid)).unwrap();
        assert_eq!(fs::read(&wrong_owner).unwrap(), b"mine");

        let real_dir = dir.path().join("other");
        fs::create_dir(&real_dir).unwrap();
        let symlink_logs = dir.path().join("symlink-logs");
        symlink(&real_dir, &symlink_logs).unwrap();
        assert!(prepare_log_dir(&symlink_logs, None).is_err());
    }

    #[test]
    fn homebrew_targets_cover_system_and_user_domains() {
        assert_eq!(
            homebrew_service_targets(true, 0, Some(501)),
            vec![
                "system/homebrew.mxcl.node_exporter",
                "gui/501/homebrew.mxcl.node_exporter",
                "user/501/homebrew.mxcl.node_exporter",
            ]
        );
        assert_eq!(
            homebrew_service_targets(true, 0, None),
            vec!["system/homebrew.mxcl.node_exporter"]
        );
        assert_eq!(
            homebrew_service_targets(false, 501, Some(502)),
            vec![
                "gui/501/homebrew.mxcl.node_exporter",
                "user/501/homebrew.mxcl.node_exporter",
            ]
        );
    }

    #[test]
    fn dispatch_rejects_bad_exporter_orders_before_touching_the_host() {
        let wg = crate::macos::wireguard::WireGuardManager::new("");
        let lan_peers_trigger = wg.tunnel_up_notify();
        let ctx = MacContext {
            node: "mac".into(),
            wire: "mac".into(),
            state_dir: String::new(),
            hub_key: Default::default(),
            hub_origin: Default::default(),
            primary_user: None,
            started_at: chrono::Utc::now(),
            sync: std::sync::Arc::new(crate::macos::sync::MacSync::new("")),
            runtime_version: None,
            awaiting_fixed_path: false,
            remote_control: Default::default(),
            terminal: crate::macos::remote_control_terminal::tests::unused(),
            devices: crate::macos::devices::Supervisor::unused(),
            routes: std::sync::Arc::new(crate::macos::vmpal::Routes::new(Box::new(|_| {
                Err("no routes".into())
            }))),
            links: std::sync::Arc::new(crate::macos::vmpal::Links::unused()),
            scaleset: std::sync::Arc::new(crate::macos::scaleset::NativeRunner::new(
                std::path::Path::new(""),
                crate::macos::scaleset::NativeRunnerConfig::default(),
            )),
            wireguard: wg,
            lan_peers_trigger,
            lan_addresses: Box::new(Vec::new),
            scans: crate::macos::context::HostScans::live(),
        };
        for (kind, params) in [
            (action::METRICS_EXPORTER_CONVERGE, json!({})),
            (
                action::METRICS_EXPORTER_CONVERGE,
                json!({"wireguard_ip": "0.0.0.0"}),
            ),
            (
                action::METRICS_EXPORTER_CONVERGE,
                json!({"wireguard_ip": "10.44.0.8", "port": 0}),
            ),
            (
                action::METRICS_EXPORTER_REMOVE,
                json!({"label": "unrelated"}),
            ),
        ] {
            let result = dispatch_order(&ctx, kind, &params);
            assert!(!result.ok);
            assert_eq!(result.error_code.as_deref(), Some("validation.failed"));
        }
    }
}
