//! `orbit-agent firewall emergency-open` and `emergency-close`: an operator on the node's console lets themselves in
//! over SSH and `WireGuard` for a limited time, with the Hub and the agent down.
//!
//! The kernel closes the opening ([`orbit_firewall::policy::emergency`]). `firewall/emergency.json` keeps what was opened
//! and until when, so that every table loaded meanwhile, after a reboot too, takes along the time that is left.

use std::time::Duration;

use chrono::{DateTime, SubsecRound as _, TimeDelta};
use orbit_firewall::policy::emergency::Opening;

use super::*;

/// The longest opening, in minutes.
pub(crate) const MAX_MINUTES: u8 = 240;
pub(crate) const DEFAULT_MINUTES: u8 = 60;

/// One opening, as the console started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    opened_at: DateTime<Utc>,
    pub(super) until: DateTime<Utc>,
    ssh_ports: Vec<u16>,
    interface: Option<String>,
}

impl Record {
    /// What the console prints about it.
    fn text(&self) -> String {
        let ssh = match csv(self.ssh_ports.iter().map(u16::to_string)) {
            _ if self.ssh_ports.is_empty() => {
                "sshd listens for nobody else on this node, so SSH stays closed. ".to_owned()
            }
            ports => format!("SSH (TCP {ports}) is open from anywhere. "),
        };
        let wireguard = match &self.interface {
            Some(interface) => {
                format!("Everything that arrives on WireGuard ({interface}) is let in. ")
            }
            None => String::new(),
        };
        format!(
            "{ssh}{wireguard}This lasts until {}.\n\
             It closes by itself. Run `orbit-agent firewall emergency-close` to end it earlier.\n",
            self.until
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        )
    }

    /// What is left of it at `now`. A clock that is behind the opening cannot tell, so nothing is.
    fn left(self, now: DateTime<Utc>) -> Option<Opening> {
        let left = (self.until - now).to_std().ok()?;
        (now >= self.opened_at && left > Duration::ZERO).then_some(Opening {
            ssh_ports: self.ssh_ports,
            interface: self.interface,
            left,
        })
    }
}

pub(super) fn path(state: &str) -> PathBuf {
    Path::new(state).join("firewall/emergency.json")
}

impl<N: Copy> HostFirewall<'_, N> {
    pub(super) fn emergency(&self) -> Result<Option<Record>, String> {
        read_json(&path(&self.roles.state))
    }

    /// The opening every table loaded now takes along.
    pub(super) fn opening(&self) -> Option<Opening> {
        match self.emergency() {
            Ok(record) => record?.left(Utc::now()),
            Err(error) => {
                tracing::warn!(%error, "cannot read the emergency opening");
                None
            }
        }
    }
}

impl<N: Observer + Copy> HostFirewall<'_, N> {
    /// Opens the confirmed table for `minutes`. A repeat starts the time again.
    pub(super) fn emergency_open(
        &self,
        minutes: u8,
        probe: impl FnOnce() -> io::Result<PolicyMode>,
    ) -> Result<Record, String> {
        let detected = check_mode(probe);
        let _turn = self.turn(confirm::TURN)?;
        let held = self.settled(detected)?;
        let ssh_ports = ssh::emergency_ports(&self.etc_ssh, self.ssh_port_env);
        let interface = self.roles.effective().wireguard_interface().to_owned();
        if [held.mode, detected].contains(&Some(PolicyMode::Coexist)) {
            return Err(refusal(&ssh_ports, &interface));
        }
        if held.rendered.is_none() {
            return Err(
                "firewall.mode_unknown: cannot tell whether UFW decides on this node".into(),
            );
        }
        let now = Utc::now().trunc_subsecs(0);
        let record = Record {
            opened_at: now,
            until: now + TimeDelta::minutes(minutes.into()),
            ssh_ports,
            interface: orbit_firewall::policy::valid_interface(&interface).then_some(interface),
        };
        let path = path(&self.roles.state);
        let former = self.emergency().ok().flatten();
        write_json(&path, &record)?;
        let load = || {
            let firewall = self.confirmed_firewall(&held);
            firewall.reload().map_err(|error| error.to_string())
        };
        load().map_err(|error| {
            // The kernel can have taken the table before it could be read back. A failed command leaves nothing open that
            // was not open before.
            let undone = match &former {
                Some(former) => write_json(&path, former),
                None => fs::remove_file(&path)
                    .map_err(|error| format!("firewall.store_failed: {}: {error}", path.display())),
            };
            match undone.and_then(|()| load()) {
                Ok(()) => error,
                Err(undo) => format!("{error}; undo: {undo}"),
            }
        })?;
        Ok(record)
    }

    /// Ends the opening now. Answers whether there was one.
    pub(super) fn emergency_close(&self) -> Result<bool, String> {
        let _turn = self.turn(confirm::TURN)?;
        let path = path(&self.roles.state);
        let recorded = match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                return Err(format!(
                    "firewall.store_failed: {}: {error}",
                    path.display()
                ));
            }
        };
        let firewall = self.confirmed_firewall(&self.settled(None)?);
        let open = firewall
            .observe()
            .map_err(|error| error.to_string())?
            .emergency;
        if open {
            firewall.reload().map_err(|error| error.to_string())?;
        }
        Ok(open || recorded)
    }
}

/// Why a node with an active `ufw` has no emergency opening, and what to run there.
fn refusal(ssh_ports: &[u16], interface: &str) -> String {
    let ports: Vec<_> = ssh_ports.iter().map(u16::to_string).collect();
    let ssh = if ports.is_empty() {
        String::new()
    } else {
        format!(
            "\n  ufw prepend allow proto tcp to any port {}",
            ports.join(",")
        )
    };
    format!(
        "firewall.emergency_unavailable: UFW decides on this node, and an accept in Orbit's table cannot override a UFW \
         drop. Open it in UFW instead:{ssh}\n  ufw prepend allow in on {interface}\n\
         UFW does not close these by itself: remove each with `ufw delete allow ...` when you are done."
    )
}

/// Runs `emergency-open` or, without `minutes`, `emergency-close` on this host, and answers what to print.
pub(crate) fn command(minutes: Option<u8>) -> Result<String, String> {
    if !root() {
        return Err("run this as root on the node's console".into());
    }
    // Only what an opening needs. A file that is damaged elsewhere must not keep the operator out.
    let (roles, env) = load_agent_settings(Path::new("/etc"), Path::new("/var/lib"), |name| {
        std::env::var(name).ok()
    })?;
    let ssh_port_env = env("ORBIT_SSH_PORT").and_then(|port| port.parse().ok());
    let host = HostFirewall::system_with(&roles, NodeNetfilter, ssh_port_env);
    let Some(minutes) = minutes else {
        return Ok(if host.emergency_close()? {
            "The emergency opening is closed.\n".into()
        } else {
            "No emergency opening was active.\n".into()
        });
    };
    let record = host.emergency_open(minutes, probe_mode)?;
    Ok(record.text())
}

#[cfg(test)]
#[path = "emergency_tests.rs"]
mod tests;
