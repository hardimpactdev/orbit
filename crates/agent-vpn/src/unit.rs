//! Boot persistence: the `orbit-vpn@<interface>.service` oneshot unit that runs `orbit-agent wireguard-up` at boot, and
//! the move off `wg-quick@<interface>.service` on hosts that older agents set up.
//!
//! The move never stops `wg-quick@<interface>`: stopping it runs `wg-quick down`, which deletes the live interface and
//! would cut the node off from the message bus. The agent changes the live interface in place and only disables the old unit,
//! so the next boot starts the new one instead.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use super::host::{self, Host};

/// The unit file `systemd` loads for this interface. It is a concrete instance file, not a template: its commands name
/// the agent installation that wrote it.
pub fn path(host: &Host) -> std::path::PathBuf {
    host.systemd.join(host.service())
}

pub fn render(host: &Host) -> String {
    render_for(host, &host.agent)
}

fn render_for(host: &Host, agent: &Path) -> String {
    let agent = agent.display();
    let interface = &host.interface;
    format!(
        "# Managed by Orbit. Applies /etc/wireguard/{interface}.conf to the kernel's WireGuard at boot.
[Unit]
Description=Orbit WireGuard interface {interface}
Wants=network-online.target nss-lookup.target
After=network-online.target nss-lookup.target systemd-resolved.service

[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart={agent} wireguard-up --interface {interface}
ExecStop={agent} wireguard-down --interface {interface}

[Install]
WantedBy=multi-user.target
"
    )
}

/// What [`ensure`] changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changes {
    pub file_changed: bool,
    pub enabled: bool,
    /// `wg-quick@<interface>` was enabled and is now disabled, without being stopped.
    pub legacy_disabled: bool,
}

/// The agent of an installed unit that is Orbit's unit for this interface, as another installation that shares the
/// interface wrote it, while that agent is still installed.
fn other_agent(host: &Host, text: &str) -> Option<PathBuf> {
    let suffix = format!(" wireguard-up --interface {}", host.interface);
    let agent = text
        .lines()
        .find_map(|line| line.strip_prefix("ExecStart=")?.strip_suffix(&suffix))
        .map(PathBuf::from)?;
    (agent != host.agent && agent.is_file() && text == render_for(host, &agent)).then_some(agent)
}

/// Whether the installed unit file is Orbit's for this interface: this installation's, or one another installation
/// that shares the interface wrote and still runs.
fn file_matches(host: &Host) -> bool {
    fs::read_to_string(path(host))
        .is_ok_and(|text| text == render(host) || other_agent(host, &text).is_some())
}

/// Installs and enables the boot unit, and disables the legacy one without stopping it. A unit another installation
/// that shares the interface installed stays as it is, so the two never rewrite each other's file.
pub fn ensure(host: &Host) -> Result<Changes, String> {
    let mut changes = Changes::default();
    let unit = path(host);
    fs::create_dir_all(&host.systemd)
        .map_err(|e| format!("create {}: {e}", host.systemd.display()))?;
    if !file_matches(host) {
        changes.file_changed = host
            .publish(&unit, render(host).as_bytes(), 0o644)
            .map_err(|e| format!("write {}: {e}", unit.display()))?;
    }
    if changes.file_changed && !host.succeeds("systemctl", &["daemon-reload"]) {
        return Err("systemctl daemon-reload failed".into());
    }
    let service = host.service();
    if !host.succeeds("systemctl", &["is-enabled", "--quiet", &service]) {
        if !host.succeeds("systemctl", &["enable", &service]) {
            return Err(format!("systemctl enable {service} failed"));
        }
        changes.enabled = true;
    }
    let legacy = host.legacy_service();
    if host.succeeds("systemctl", &["is-enabled", "--quiet", &legacy]) {
        // Never `--now`: stopping wg-quick deletes the live interface.
        if !host.succeeds("systemctl", &["disable", &legacy]) {
            return Err(format!("systemctl disable {legacy} failed"));
        }
        changes.legacy_disabled = true;
    }
    Ok(changes)
}

/// Starts the boot unit when systemd does not count it active yet. Its `wireguard-up` applies the stored file in
/// place, so a running tunnel stays up. Call it without the WireGuard lock, which `wireguard-up` takes. Answers
/// whether it started the unit.
pub fn activate(host: &Host) -> Result<bool, String> {
    let service = host.service();
    if host.succeeds("systemctl", &["is-active", "--quiet", &service]) {
        return Ok(false);
    }
    if host.succeeds("systemctl", &["start", &service]) {
        Ok(true)
    } else {
        Err(format!("systemctl start {service} failed"))
    }
}

/// Whether the boot unit is installed as rendered and enabled, and the legacy unit is not enabled.
pub fn matches(host: &Host) -> bool {
    file_matches(host)
        && host.succeeds("systemctl", &["is-enabled", "--quiet", &host.service()])
        && !host.succeeds(
            "systemctl",
            &["is-enabled", "--quiet", &host.legacy_service()],
        )
}

/// Disables and stops the boot unit and the legacy one, keeping the unit file. Answers whether one was enabled or
/// running.
pub fn stop(host: &Host) -> bool {
    let mut stopped = false;
    for service in [host.service(), host.legacy_service()] {
        if host.succeeds("systemctl", &["is-enabled", "--quiet", &service])
            || host.succeeds("systemctl", &["is-active", "--quiet", &service])
        {
            host.succeeds("systemctl", &["disable", "--now", &service]);
            stopped = true;
        }
    }
    stopped
}

/// Whether the boot unit is enabled or running.
pub fn running(host: &Host) -> bool {
    let service = host.service();
    host.succeeds("systemctl", &["is-enabled", "--quiet", &service])
        || host.succeeds("systemctl", &["is-active", "--quiet", &service])
}

/// Disables and stops the boot unit and the legacy one, and deletes the unit file. Used when the interface goes away
/// for good.
pub fn remove(host: &Host) {
    stop(host);
    if path(host).exists() {
        let _ = host::remove(&path(host));
        host.succeeds("systemctl", &["daemon-reload"]);
    }
}

const WG_QUICK_PROFILE: &str = "wg-quick";
const WG_QUICK_LOCAL: &str = "local/wg-quick";
/// The marker line older agents wrote before their rules in `local/wg-quick`.
const LEGACY_MARKER: &str = "\n  # Orbit WireGuard split DNS\n";
/// The rules older agents appended after the marker, so wg-quick's hooks could reach `systemd-resolved`.
const LEGACY_RULES: &str = r#"  dbus (send)
      bus=system
      path=/org/freedesktop/resolve1
      interface=org.freedesktop.resolve1.Manager
      member="{RevertLink,GetLink,SetLinkDefaultRoute}"
      peer=(name=org.freedesktop.resolve1, label=unconfined),

  dbus (send)
      bus=system
      path=/org/freedesktop/resolve1/link/*
      interface=org.freedesktop.DBus.Properties
      member="{Get,GetAll}"
      peer=(name=org.freedesktop.resolve1, label=unconfined),

  file r /etc/nsswitch.conf,
  file r /etc/passwd,
"#;

/// Removes the AppArmor rules older agents added to `local/wg-quick` for wg-quick's DNS hooks; no hook runs any more.
/// Other local rules stay. A missing file, profile or `apparmor_parser` is fine. Answers whether the rules were there.
pub fn remove_legacy_apparmor(host: &Host) -> io::Result<bool> {
    let local = host.apparmor.join(WG_QUICK_LOCAL);
    let contents = match fs::read_to_string(&local) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let block = format!("{LEGACY_MARKER}{LEGACY_RULES}");
    let Some(at) = contents.find(&block) else {
        return Ok(false);
    };
    // The profile is shared by every interface, whose WireGuard locks are separate.
    let directory = fs::File::open(&host.apparmor)?;
    rustix::fs::flock(&directory, rustix::fs::FlockOperation::LockExclusive)?;
    let mut rest = format!("{}{}", &contents[..at], &contents[at + block.len()..]);
    if rest.trim().is_empty() {
        host::remove(&local)?;
    } else {
        if !rest.ends_with('\n') {
            rest.push('\n');
        }
        let mode = {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(&local)?.permissions().mode()
        };
        host.publish(&local, rest.as_bytes(), mode)?;
    }
    let profile = host.apparmor.join(WG_QUICK_PROFILE);
    if profile.exists()
        && host.has_tool("apparmor_parser")
        && !host.succeeds("apparmor_parser", &["-r", &profile.to_string_lossy()])
    {
        tracing::warn!(
            "could not reload the wg-quick AppArmor profile after removing Orbit's rules"
        );
    }
    Ok(true)
}

#[cfg(any(test, feature = "test-util"))]
pub(crate) fn legacy_apparmor_block() -> String {
    format!("{LEGACY_MARKER}{LEGACY_RULES}")
}
