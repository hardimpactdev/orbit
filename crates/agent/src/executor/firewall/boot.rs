//! `orbit-agent firewall restore`, and the systemd unit that runs it before the node's network starts.
//!
//! The agent starts after the network, so without the unit a reboot leaves every listener open until the agent has loaded
//! its table. The unit loads the same confirmed table from the same files ([`HostFirewall::confirmed_firewall`]) and asks
//! nobody: no Hub, no Docker, no `ufw`. Neither the WireGuard interface nor a bridge exists that early. The rules match
//! interfaces by name, and the zones are the saved ones. A grant for an address that is not up yet comes with the agent's
//! next repair, as after every start.
//!
//! While an attempt to retire `ufw` is marked ([`super::retire`]), the unit loads that attempt's table: `ufw` can be off
//! then, and the agent brings it back only later.
//!
//! The agent installs the unit on a node whose confirmed mode is `Enforce`, and takes it away when `ufw` decides. It never
//! starts it: the running node has its table. Nothing requires the unit, so when it fails the boot goes on, the agent
//! loads the table as it starts, and the node reports why ([`BootUnit`]).

use std::os::unix::net::UnixDatagram;
use std::time::Duration;

use orbit_command::BoundedCommand;
use orbit_proto::firewall::{BootUnit, BootUnitState};

use super::*;

/// Where systemd reads the units of the host's administrator.
const UNITS: &str = "/etc/systemd/system";

/// How long one `systemctl` command may take.
pub(super) const LIMIT: Duration = Duration::from_secs(20);

/// How many of them one install or removal and the look after it run at most.
pub(super) const COMMANDS: u32 = 5;

/// The longest reason a failed run leaves behind, in characters.
const REASON: usize = 300;

/// The unit's name for this name prefix.
pub(crate) fn unit(prefix: &str) -> String {
    format!("{prefix}-agent-firewall.service")
}

/// The unit's file.
pub(crate) fn file(prefix: &str) -> PathBuf {
    Path::new(UNITS).join(unit(prefix))
}

/// The files that change when someone installs, edits, enables or disables the unit.
pub(super) fn watched(prefix: &str) -> [String; 2] {
    let unit = unit(prefix);
    [
        format!("{UNITS}/{unit}"),
        format!("{UNITS}/multi-user.target.wants/{unit}"),
    ]
}

/// The unit.
///
/// - `nftables.service` can empty the kernel's tables when it starts, so the table is loaded after it.
/// - It stays active after its run, so starting it again does nothing. Beside a running agent the command would end the
///   agent's replica grants.
/// - A oneshot has no time limit of its own, and the network waits for this one.
fn render(prefix: &str) -> String {
    format!(
        "# Managed by Orbit. Loads the confirmed firewall before the network starts.
[Unit]
Description=Orbit firewall before the network
DefaultDependencies=no
Wants=network-pre.target
After=local-fs.target nftables.service
Before=network-pre.target shutdown.target
Conflicts=shutdown.target
WantsMountsFor=/etc/{prefix} /opt/{prefix}-agent /var/lib/{prefix}

[Service]
Type=oneshot
RemainAfterExit=yes
NotifyAccess=main
TimeoutStartSec=30
EnvironmentFile=/etc/{prefix}/agent.env
ExecStart=/opt/{prefix}-agent/current/bin/orbit-agent firewall restore

[Install]
WantedBy=multi-user.target
"
    )
}

/// The systemd that manages the agent.
#[derive(Clone)]
pub(super) struct Systemd<'a> {
    /// [`UNITS`].
    pub(super) units: PathBuf,
    /// Runs `systemctl` with these arguments, and answers what it printed.
    pub(super) systemctl: &'a (dyn Fn(&[&str]) -> Result<String, String> + Sync),
}

impl Systemd<'static> {
    /// None for an agent that systemd did not start: such a run installs nothing on the host.
    pub(super) fn system() -> Option<Self> {
        orbit_agent_tools::agent_install::under_systemd().then(|| Self {
            units: UNITS.into(),
            systemctl: &systemctl,
        })
    }
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut command = BoundedCommand::new("systemctl", LIMIT);
    command.args(args).output_limit(16 * 1024);
    let ended = command
        .run()
        .map_err(|error| format!("systemctl {}: {error}", args[0]))?;
    if ended.success() {
        Ok(ended.stdout_lossy())
    } else {
        let why = ended.stderr_lossy();
        Err(format!("systemctl {}: {}", args[0], why.trim()))
    }
}

/// What systemd says about the unit.
struct Shown(String);

impl Shown {
    fn value(&self, name: &str) -> &str {
        let mut lines = self.0.lines();
        lines
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_default()
    }

    /// Whether every boot runs it. `enabled-runtime` ends with this one.
    fn is_enabled(&self) -> bool {
        self.value("UnitFileState") == "enabled"
    }

    /// Whether systemd holds another file than the one on disk.
    fn is_outdated(&self) -> bool {
        self.value("NeedDaemonReload") == "yes"
    }

    /// Why the unit's run failed: what the command said, or how systemd saw it end when it said nothing.
    fn failure(&self) -> Option<String> {
        if self.value("ActiveState") != "failed" {
            return None;
        }
        Some(match self.value("StatusText") {
            "" => format!(
                "systemd: {}, exit status {}",
                self.value("Result"),
                self.value("ExecMainStatus")
            ),
            said => said.to_owned(),
        })
    }
}

impl Systemd<'_> {
    fn show(&self, unit: &str) -> Result<Shown, String> {
        let asked = "--property=UnitFileState,NeedDaemonReload,ActiveState,Result,ExecMainStatus,StatusText";
        let shown = Shown((self.systemctl)(&["show", asked, "--", unit])?);
        if shown.value("ActiveState").is_empty() {
            return Err("systemctl show: systemd gave no state".into());
        }
        Ok(shown)
    }

    fn run(&self, args: &[&str]) -> Result<(), String> {
        (self.systemctl)(args).map(drop)
    }

    /// Whether something has the unit's place.
    pub(super) fn has(&self, prefix: &str) -> bool {
        fs::symlink_metadata(self.units.join(unit(prefix))).is_ok()
    }

    /// Installs and enables the unit, or finishes an install that was cut off. A repeat changes nothing. Answers whether
    /// this one did.
    pub(super) fn install(&self, prefix: &str) -> Result<bool, String> {
        let unit = unit(prefix);
        let path = self.units.join(&unit);
        let mut changed =
            orbit_atomic_file::publish_file_if_changed(&path, render(prefix).as_bytes(), 0o644)
                .map_err(|error| format!("write {}: {error}", path.display()))?;
        let shown = self.show(&unit)?;
        if changed || shown.is_outdated() {
            self.run(&["daemon-reload"])?;
            changed = true;
        }
        if !shown.is_enabled() {
            self.run(&["enable", "--", &unit])?;
            changed = true;
        }
        if changed && !self.show(&unit)?.is_enabled() {
            return Err(format!("systemd did not enable {unit}"));
        }
        Ok(changed)
    }

    /// Takes the unit away, its file last, so that one that was cut off goes on. Answers whether there was one.
    pub(super) fn remove(&self, prefix: &str) -> Result<bool, String> {
        let unit = unit(prefix);
        let path = self.units.join(&unit);
        if fs::symlink_metadata(&path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound) {
            return Ok(false);
        }
        self.run(&["disable", "--now", "--", &unit])?;
        // Only one that failed has anything to forget.
        let _ = self.run(&["reset-failed", "--", &unit]);
        fs::remove_file(&path).map_err(|error| format!("remove {}: {error}", path.display()))?;
        self.run(&["daemon-reload"])?;
        Ok(true)
    }

    pub(super) fn observe(&self, prefix: &str) -> Result<BootUnit, String> {
        let unit = unit(prefix);
        let path = self.units.join(&unit);
        let is_installed = match fs::read(&path) {
            Ok(held) => held == render(prefix).as_bytes(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("read {}: {error}", path.display())),
        };
        let shown = self.show(&unit)?;
        Ok(BootUnit {
            state: match (is_installed, shown.is_enabled()) {
                (false, _) => BootUnitState::Missing,
                (true, false) => BootUnitState::Disabled,
                (true, true) => BootUnitState::Enabled,
            },
            failure: shown.failure().map(|why| reason(&why)),
        })
    }
}

impl<N: Copy> HostFirewall<'_, N> {
    /// Makes the unit follow the confirmed mode. Before there is one, nothing changes. A failure is logged and shows in the
    /// node's state: it stops neither the agent nor the change of the table. A marked attempt to retire `ufw` keeps the unit
    /// as it is.
    pub(super) fn settle_boot_unit(&self) {
        let Some(systemd) = &self.systemd else { return };
        let prefix = &self.roles.prefix;
        let settled = self.protection().and_then(|protection| {
            if protection.is_some() {
                return Ok(false);
            }
            match self.held()?.mode {
                Some(PolicyMode::Enforce) => systemd.install(prefix),
                Some(_) => systemd.remove(prefix),
                None => Ok(false),
            }
        });
        match settled {
            Ok(true) => tracing::info!(unit = unit(prefix), "firewall boot unit settled"),
            Ok(false) => {}
            Err(error) => tracing::warn!(%error, "cannot settle the firewall boot unit"),
        }
    }

    pub(super) fn boot_unit(&self) -> BootUnit {
        let Some(systemd) = &self.systemd else {
            return BootUnitState::Unknown.into();
        };
        systemd.observe(&self.roles.prefix).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the firewall boot unit");
            BootUnitState::Unknown.into()
        })
    }
}

impl<N: Kernel + Copy> HostFirewall<'_, N> {
    /// Loads the saved confirmed table, and answers whether the kernel held another. On a shared host nothing changes.
    ///
    /// It makes up nothing: without a confirmed policy it fails, and the kernel stays as it is. A candidate that waits for
    /// its confirmation is no part of what is saved, unless `ufw` can be off for it, and the agent settles it. So does it
    /// with rules that `ufw` still has to delete, since `ufw` is not asked here.
    pub(super) fn restore_saved(&self) -> Result<bool, String> {
        if self.saved()?.is_none() {
            return Ok(false);
        }
        self.take_over_grants()?;
        let _turn = self.turn(confirm::TURN)?;
        match self.saved()? {
            Some(confirmed) => self.load_kernel(&confirmed),
            None => Ok(false),
        }
    }

    /// The confirmed policy of a node that enforces it, or the one of a marked attempt to; None on a shared host.
    fn saved(&self) -> Result<Option<Stored>, String> {
        if let Some(protection) = self.protection()? {
            return Ok(Some(protection));
        }
        let stored = self.load()?;
        if stored.mode == Some(PolicyMode::Coexist) {
            return Ok(None);
        }
        if stored.rendered.is_none() {
            return Err(format!(
                "firewall.store_failed: {} holds no confirmed firewall",
                self.stored_path().display()
            ));
        }
        Ok(Some(stored))
    }
}

/// An error as one short line without credentials.
fn reason(error: &str) -> String {
    let safe = orbit_redact::redact_credentials(error);
    let words: Vec<_> = safe.split_whitespace().collect();
    words.join(" ").chars().take(REASON).collect()
}

/// Leaves `reason` with systemd, which keeps it as long as it counts the unit as failed.
fn tell(socket: &Path, reason: &str) -> io::Result<()> {
    let status = format!("STATUS={reason}");
    UnixDatagram::unbound()?
        .send_to(status.as_bytes(), socket)
        .map(drop)
}

/// Runs `orbit-agent firewall restore` on this host, for its unit.
pub(crate) fn command() -> Result<(), String> {
    let restore = || {
        if !root() {
            return Err("run this as root".to_owned());
        }
        let (roles, _) = load_agent_settings(Path::new("/etc"), Path::new("/var/lib"), |name| {
            std::env::var(name).ok()
        })?;
        HostFirewall::system_with(&roles, NodeNetfilter, None).restore_saved()
    };
    let changed = restore().map_err(|error| {
        let reason = reason(&error);
        if let Some(socket) = std::env::var_os("NOTIFY_SOCKET")
            && let Err(error) = tell(Path::new(&socket), &reason)
        {
            tracing::warn!(%error, "cannot tell systemd why the firewall was not restored");
        }
        reason
    })?;
    tracing::info!(changed, "confirmed firewall loaded");
    Ok(())
}

#[cfg(test)]
#[path = "boot_tests.rs"]
pub(super) mod tests;
