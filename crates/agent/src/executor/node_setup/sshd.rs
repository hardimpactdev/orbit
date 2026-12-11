//! Closing root SSH login during `node.setup`.
//!
//! Writes `/etc/ssh/sshd_config.d/01-<prefix>.conf` (`PermitRootLogin no`) through `orbit-host`'s
//! `swap_file`. The drop-in goes live only when `sshd -t` accepts it, the effective config refuses
//! root, and the login user can still log in by key alone; else the old file comes back. sshd
//! reloads only on a change, and a failed reload puts the old file back and reloads again.

use std::path::Path;
use std::time::Duration;

const DROP_IN: &[u8] = b"# Managed by Orbit (node.setup).\nPermitRootLogin no\n";

/// The sshd commands `close_root_login` needs.
pub trait Sshd {
    /// `sshd -t`.
    fn test(&self) -> Result<(), String>;
    /// `sshd -T` for a connection by `user`.
    fn effective(&self, user: &str) -> Result<String, String>;
    fn reload(&self) -> Result<(), String>;
}

pub struct SystemSshd;

/// One `sshd` or `systemctl` call's bound.
const SSHD_LIMIT: Duration = Duration::from_secs(60);

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let mut command = orbit_command::BoundedCommand::new(program, SSHD_LIMIT);
    command.args(args);
    let out = command.run().map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{program} {}: {}",
            args.join(" "),
            orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5)
        ))
    }
}

impl Sshd for SystemSshd {
    fn test(&self) -> Result<(), String> {
        // sshd -t wants its privilege separation folder.
        std::fs::create_dir_all("/run/sshd").map_err(|e| format!("/run/sshd: {e}"))?;
        run("/usr/sbin/sshd", &["-t"]).map(drop)
    }

    fn effective(&self, user: &str) -> Result<String, String> {
        run(
            "/usr/sbin/sshd",
            &[
                "-T",
                "-C",
                &format!("user={user},host=localhost,addr=127.0.0.1"),
            ],
        )
    }

    fn reload(&self) -> Result<(), String> {
        run("systemctl", &["try-reload-or-restart", "ssh.service"]).map(drop)
    }
}

/// The owner and mode of a file `close_root_login` writes.
#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
}

impl Owner {
    pub const ROOT: Self = Self {
        uid: 0,
        gid: 0,
        mode: 0o644,
    };
}

/// Installs the drop-in that closes root login and answers whether it changed anything.
pub fn close_root_login(
    sshd: &dyn Sshd,
    dest: &Path,
    owner: Owner,
    user: &str,
) -> Result<bool, String> {
    // The folder may be missing on a minimal sshd; Ubuntu's sshd_config includes it.
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let swap = orbit_host::swap_file(dest, DROP_IN, owner.uid, owner.gid, owner.mode)
        .map_err(|e| format!("{}: {e}", dest.display()))?;
    let Some(swap) = swap else {
        check_effective(sshd, user)?;
        return Ok(false);
    };
    let undo = |error: String| match swap.undo() {
        Ok(()) => error,
        Err(undo) => format!("{error}; restore {}: {undo}", dest.display()),
    };
    let checked = sshd
        .test()
        .map_err(|e| format!("sshd -t rejected the drop-in: {e}"))
        .and_then(|()| check_effective(sshd, user));
    if let Err(error) = checked {
        return Err(undo(error));
    }
    if let Err(error) = sshd.reload() {
        let error = undo(format!("reload sshd: {error}"));
        return Err(match sshd.reload() {
            Ok(()) => error,
            Err(again) => format!("{error}; reload the old config: {again}"),
        });
    }
    Ok(true)
}

/// The effective config refuses root and lets `user` log in by key alone.
fn check_effective(sshd: &dyn Sshd, user: &str) -> Result<(), String> {
    let root = sshd.effective("root")?;
    let permit = root
        .lines()
        .find_map(|l| l.strip_prefix("permitrootlogin "))
        .unwrap_or("unset");
    if permit != "no" {
        return Err(format!(
            "the effective sshd config still permits root login (permitrootlogin {permit}): another setting wins, or sshd_config does not include sshd_config.d"
        ));
    }
    let effective = sshd.effective(user)?;
    if !effective.lines().any(|l| l == "pubkeyauthentication yes") {
        return Err(format!("{user} could not log in by key"));
    }
    let methods = effective
        .lines()
        .find_map(|l| l.strip_prefix("authenticationmethods "))
        .unwrap_or("any");
    if !methods
        .split_ascii_whitespace()
        .any(|m| m == "any" || m == "publickey")
    {
        return Err(format!("{user} could not log in by key alone: {methods}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn mine() -> Owner {
        Owner {
            uid: unsafe { libc::geteuid() },
            gid: unsafe { libc::getegid() },
            mode: 0o644,
        }
    }

    /// sshd as a function of the drop-in's content.
    struct FakeSshd<'a> {
        dest: &'a Path,
        /// What another drop-in forces, which wins over ours.
        root_override: Option<&'a str>,
        user_methods: &'a str,
        reload_fails: bool,
        reloads: Cell<u32>,
    }

    impl<'a> FakeSshd<'a> {
        fn new(dest: &'a Path) -> Self {
            Self {
                dest,
                root_override: None,
                user_methods: "any",
                reload_fails: false,
                reloads: Cell::new(0),
            }
        }
    }

    impl Sshd for FakeSshd<'_> {
        fn test(&self) -> Result<(), String> {
            Ok(())
        }

        fn effective(&self, user: &str) -> Result<String, String> {
            let ours = std::fs::read(self.dest).is_ok_and(|b| b == DROP_IN);
            let root = match (self.root_override, ours) {
                (Some(forced), _) => forced,
                (None, true) => "no",
                (None, false) => "yes",
            };
            Ok(format!(
                "user {user}\npermitrootlogin {root}\npubkeyauthentication yes\nauthenticationmethods {}\n",
                self.user_methods
            ))
        }

        fn reload(&self) -> Result<(), String> {
            self.reloads.set(self.reloads.get() + 1);
            if self.reload_fails && self.reloads.get() == 1 {
                Err("ssh.service failed".into())
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn closes_root_login_once() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sshd_config.d/01-orbit.conf");
        let sshd = FakeSshd::new(&dest);
        assert!(close_root_login(&sshd, &dest, mine(), "orbit").unwrap());
        assert_eq!(std::fs::read(&dest).unwrap(), DROP_IN);
        assert_eq!(sshd.reloads.get(), 1);
        // A repeat changes nothing and does not reload.
        assert!(!close_root_login(&sshd, &dest, mine(), "orbit").unwrap());
        assert_eq!(sshd.reloads.get(), 1);
    }

    #[test]
    fn rolls_back_when_another_drop_in_wins() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("01-orbit.conf");
        std::fs::write(&dest, b"# old\n").unwrap();
        let sshd = FakeSshd {
            root_override: Some("yes"),
            ..FakeSshd::new(&dest)
        };
        let err = close_root_login(&sshd, &dest, mine(), "orbit").unwrap_err();
        assert!(
            err.starts_with(
                "the effective sshd config still permits root login (permitrootlogin yes)"
            ),
            "{err}"
        );
        assert_eq!(std::fs::read(&dest).unwrap(), b"# old\n");
        assert_eq!(sshd.reloads.get(), 0);
    }

    #[test]
    fn rolls_back_when_key_login_would_break() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("01-orbit.conf");
        let sshd = FakeSshd {
            user_methods: "publickey,password",
            ..FakeSshd::new(&dest)
        };
        let err = close_root_login(&sshd, &dest, mine(), "orbit").unwrap_err();
        assert!(err.contains("by key alone"), "{err}");
        assert!(!dest.exists());
    }

    #[test]
    fn a_failed_reload_restores_and_reloads_the_old_config() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("01-orbit.conf");
        let sshd = FakeSshd {
            reload_fails: true,
            ..FakeSshd::new(&dest)
        };
        let err = close_root_login(&sshd, &dest, mine(), "orbit").unwrap_err();
        assert!(err.starts_with("reload sshd"), "{err}");
        assert!(!dest.exists());
        assert_eq!(sshd.reloads.get(), 2);
    }
}
