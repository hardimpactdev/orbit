//! Isolated UFW coexistence shim for shared hosts (such as Beast) where an external active `ufw` owns host policy.
//!
//! Pure Orbit nodes never install or run `ufw`; on those hosts [`is_active`] is `false` and the bridge helpers are
//! no-ops. When an external `ufw` is active, [`ensure_bridge`] adds two static rules scoped to the Instance bridge
//! (`allow in on <bridge>` and `route allow in on <bridge> out on docker0` — never `to any`). This is the only module
//! in the workspace that invokes the `ufw` CLI.

use std::process::Command;

use crate::policy;

const UFW: &str = "ufw";

fn run(ufw: &str, args: &[&str]) -> Result<Option<String>, String> {
    let out = match Command::new(ufw).args(args).output() {
        Ok(out) => out,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("ufw: {e}")),
    };
    out.status
        .success()
        .then(|| Some(String::from_utf8_lossy(&out.stdout).into_owned()))
        .ok_or_else(|| format!("ufw exited with {}", out.status))
}

fn has_comment(added: &str, comment: &str) -> bool {
    added
        .lines()
        .any(|l| l.trim_end().ends_with(&format!(" comment '{comment}'")))
}

/// Whether an external `ufw` is installed and active on this host.
#[must_use]
pub fn is_active() -> bool {
    is_active_with(UFW)
}

pub(crate) fn is_active_with(ufw: &str) -> bool {
    matches!(run(ufw, &["status"]), Ok(Some(s)) if s.lines().any(|l| l.trim() == "Status: active"))
}

/// Ensures the two static bridge coexistence rules when an external `ufw` is active.
///
/// # Errors
///
/// Returns an error if `bridge` is invalid or `ufw` fails while reading or adding a rule.
pub fn ensure_bridge(bridge: &str) -> Result<bool, String> {
    ensure_bridge_with(bridge, UFW)
}

pub(crate) fn ensure_bridge_with(bridge: &str, ufw: &str) -> Result<bool, String> {
    if !policy::valid_interface(bridge) {
        return Err(format!("invalid bridge interface name: {bridge}"));
    }
    let Some(added) = is_active_with(ufw)
        .then(|| run(ufw, &["show", "added"]))
        .transpose()?
        .flatten()
    else {
        return Ok(false);
    };
    let (c_in, c_dk) = (format!("{bridge}-in"), format!("{bridge}-docker"));
    let specs: [(&str, &[&str]); 2] = [
        (&c_in, &["allow", "in", "on", bridge, "comment", &c_in]),
        (
            &c_dk,
            &[
                "route", "allow", "in", "on", bridge, "out", "on", "docker0", "comment", &c_dk,
            ],
        ),
    ];
    let mut changed = false;
    for (c, args) in specs {
        if !has_comment(&added, c) {
            run(ufw, args)?;
            changed = true;
        }
    }
    Ok(changed)
}

/// Removes the two static bridge coexistence rules when `ufw` is installed.
///
/// # Errors
///
/// Returns an error if `bridge` is invalid or `ufw` fails while deleting a rule.
pub fn remove_bridge(bridge: &str) -> Result<bool, String> {
    remove_bridge_with(bridge, UFW)
}

pub(crate) fn remove_bridge_with(bridge: &str, ufw: &str) -> Result<bool, String> {
    if !policy::valid_interface(bridge) {
        return Err(format!("invalid bridge interface name: {bridge}"));
    }
    let Some(added) = run(ufw, &["show", "added"])? else {
        return Ok(false);
    };
    let (c_in, c_dk) = (format!("{bridge}-in"), format!("{bridge}-docker"));
    let specs: [(&str, &[&str]); 2] = [
        (
            &c_in,
            &[
                "--force", "delete", "allow", "in", "on", bridge, "comment", &c_in,
            ],
        ),
        (
            &c_dk,
            &[
                "--force", "route", "delete", "allow", "in", "on", bridge, "out", "on", "docker0",
                "comment", &c_dk,
            ],
        ),
    ];
    let mut changed = false;
    for (c, args) in specs {
        if has_comment(&added, c) {
            run(ufw, args)?;
            changed = true;
        }
    }
    Ok(changed)
}

#[cfg(test)]
#[path = "ufw_shim_tests.rs"]
mod tests;
