//! Sealed orders for the launchd-managed macOS node exporter.

use std::{
    env, fs,
    io::{self, Write as _},
    os::unix::fs::{MetadataExt as _, PermissionsExt as _},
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

use super::{host, nats::MacContext};

const FORMULA: &str = "node_exporter";
const HOMEBREW_LABEL: &str = "homebrew.mxcl.node_exporter";
const LABEL: &str = "dev.hardimpact.orbit.node-exporter";
const PLIST: &str = "dev.hardimpact.orbit.node-exporter.plist";
const PLIST_MODE: u32 = 0o644;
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
        Some(service_user(primary_user)?)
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
    let primary_uid = primary_user.and_then(host::user_uid).filter(|&uid| uid > 0);
    stop_homebrew_service(primary_user, primary_uid)?;

    let logs = if host::is_root() {
        Path::new("/Library/Logs/Orbit")
    } else {
        Path::new(&ctx.state_dir)
    };
    fs::create_dir_all(logs)
        .map_err(|err| failed(format!("create exporter log directory: {err}")))?;
    let plist = plist_contents(&input, &binary, logs, user.as_deref());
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

fn invalid(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("validation.failed", error)
}

fn failed(error: impl std::fmt::Display) -> ActionError {
    ActionError::coded("metrics.exporter_action_failed", error)
}

fn find_exporter(primary_user: Option<&str>) -> Option<String> {
    host::run_output(host::user_command(primary_user, "brew", &["--prefix"]))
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
    let _ = host::run_output(host::user_command(
        primary_user,
        "brew",
        &["services", "stop", FORMULA],
    ));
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

fn service_user(primary_user: Option<&str>) -> Result<String, ActionError> {
    let lookup = |user: &str| host::user_uid(user).is_some_and(|uid| uid > 0);
    if let Some(user) = primary_user {
        // Restrict sudo and launchd to an existing, unprivileged local username.
        let mut bytes = user.bytes();
        let safe = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b));
        if !safe || !lookup(user) {
            return Err(invalid(
                "the exporter requires an unprivileged primary user",
            ));
        }
        return Ok(user.into());
    }
    // Darwin usually names the nobody account without a leading underscore.
    ["_nobody", "nobody"]
        .into_iter()
        .find(|user| lookup(user))
        .map(str::to_owned)
        .ok_or_else(|| failed("no unprivileged nobody account found for the exporter"))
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
    let stdout = xml_escape(&logs.join("node-exporter.log").to_string_lossy());
    let stderr = xml_escape(&logs.join("node-exporter.err.log").to_string_lossy());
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
    use crate::macos::nats::dispatch_order;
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
            Path::new("/Library/Logs/Orbit"),
            Some("nick"),
        );
        assert!(
            system.contains("<key>Label</key><string>dev.hardimpact.orbit.node-exporter</string>")
        );
        assert!(
            system.contains("/some &lt;brew&gt; &amp; &quot;user&apos;s&quot;/bin/node_exporter")
        );
        assert!(system.contains("<string>--web.listen-address=10.44.0.8:9123</string>"));
        assert!(system.contains("<key>RunAtLoad</key><true/>"));
        assert!(system.contains("<key>KeepAlive</key><true/>"));
        assert!(system.contains("<key>ThrottleInterval</key><integer>5</integer>"));
        assert!(system.contains("<key>UserName</key><string>nick</string>"));
        assert!(system.contains("/Library/Logs/Orbit/node-exporter.log"));

        let user = plist_contents(&input, binary, Path::new("/state & logs"), None);
        assert!(!user.contains("<key>UserName</key>"));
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
        let ctx = MacContext {
            node: "mac".into(),
            state_dir: String::new(),
            primary_user: None,
            started_at: chrono::Utc::now(),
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
