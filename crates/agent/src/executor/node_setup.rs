//! `node.setup`: the node's setup after node:add's SSH step. The Gateway sends it once the agent's first heartbeat
//! arrived. Each step is idempotent; add later node setup steps here.
//!
//! 1. Install gnupg: signed apt repositories need it (`tool.repository_failed` without it), and the stock Ubuntu 26.04
//!    image lacks it.
//! 2. Check the login user can still log in by the Gateway's key and has its sudo rule.
//! 3. With `harden_ssh` (false on a node shared with the running Orbit, which may still reach it as root), close root SSH
//!    login with the drop-in `/etc/ssh/sshd_config.d/01-<prefix>.conf` (`PermitRootLogin no`), under a
//!    lock. The drop-in goes live only when `sshd -t` accepts it, the effective config refuses root, and the login user
//!    can still log in by key alone; else the old file comes back. sshd reloads only on a change, and a failed reload
//!    puts the old file back and reloads again.
//!
//! The steps come from the Swamp `node-bootstrap` workflow this replaces; the write, validate, load and restore order
//! from the old agent's `config.apply` (`apps/agent/crates/host/src/config.rs`), through `orbit-host`'s `swap_file`.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

use super::{Context, role, roles};

const DROP_IN: &[u8] = b"# Managed by Orbit (node.setup).\nPermitRootLogin no\n";

pub fn node_setup(ctx: &Context, params: &Value) -> Result<Value, String> {
    let user = text(params, "login_user")?;
    let key = text(params, "public_key")?;
    let harden_ssh = params["harden_ssh"]
        .as_bool()
        .ok_or("params.harden_ssh must be a boolean")?;
    if !orbit_proto::is_login_user(user) {
        return Err("params.login_user must be a user name other than root".into());
    }
    let key = key_fields(key).ok_or("params.public_key must be one SSH public key")?;
    let prefix = &ctx.roles.prefix;

    let gnupg = {
        let _lock = role::lock(&ctx.roles)?;
        roles::install_packages(&["gnupg"]).map_err(|e| format!("gnupg: {e}"))?
    };

    let account = Account::lookup(user)?;
    account.check_key_login(&key)?;
    check_sudo_rule(
        &PathBuf::from(format!("/etc/sudoers.d/{prefix}-{user}")),
        user,
    )?;

    let root_login = if harden_ssh {
        std::fs::create_dir_all(&ctx.roles.state)
            .map_err(|e| format!("{}: {e}", ctx.roles.state))?;
        let lock = format!("{}/sshd.lock", ctx.roles.state);
        let _lock = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            &lock,
            orbit_host::LOCK_WAIT,
        )
        .map_err(|f| format!("{}: {}", f.code, f.detail))?;
        let dest = PathBuf::from(format!("/etc/ssh/sshd_config.d/01-{prefix}.conf"));
        let changed = close_root_login(&SystemSshd, &dest, Owner::ROOT, user)?;
        json!({"state": "closed", "sshd_drop_in": dest, "changed": changed})
    } else {
        json!({"state": "unchanged"})
    };
    Ok(json!({"gnupg_installed": gnupg, "login_user": user, "root_login": root_login}))
}

fn text<'a>(params: &'a Value, name: &str) -> Result<&'a str, String> {
    params[name]
        .as_str()
        .ok_or_else(|| format!("params.{name} is required"))
}

/// The algorithm and base64 fields of one public key line.
fn key_fields(line: &str) -> Option<(String, String)> {
    let mut fields = line.split_ascii_whitespace();
    let algorithm = fields.next()?;
    let data = fields.next()?;
    (algorithm.starts_with("ssh-")
        || algorithm.starts_with("ecdsa-")
        || algorithm.starts_with("sk-"))
    .then(|| (algorithm.to_string(), data.to_string()))
}

/// A local account, as `getent passwd` reads it.
struct Account {
    name: String,
    uid: u32,
    home: PathBuf,
    shell: String,
}

impl Account {
    fn lookup(user: &str) -> Result<Self, String> {
        let out = Command::new("getent")
            .args(["passwd", user])
            .output()
            .map_err(|e| format!("getent: {e}"))?;
        if !out.status.success() {
            return Err(format!("login user {user} does not exist"));
        }
        Self::parse(&String::from_utf8_lossy(&out.stdout))
            .ok_or_else(|| format!("unreadable passwd entry for {user}"))
    }

    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.trim_end().split(':').collect();
        if fields.len() != 7 {
            return None;
        }
        Some(Self {
            name: fields[0].into(),
            uid: fields[2].parse().ok()?,
            home: fields[5].into(),
            shell: fields[6].into(),
        })
    }

    /// The account can log in by `key`: a login shell, and `authorized_keys` holds the key in files and folders sshd's
    /// `StrictModes` accepts (owned by the user or root, not writable by group or others).
    fn check_key_login(&self, key: &(String, String)) -> Result<(), String> {
        if self.shell.ends_with("/nologin")
            || self.shell.ends_with("/false")
            || self.shell.is_empty()
        {
            return Err(format!("login user {} has no login shell", self.name));
        }
        let ssh = self.home.join(".ssh");
        let keys = ssh.join("authorized_keys");
        for path in [&self.home, &ssh, &keys] {
            let meta =
                std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
            if (meta.uid() != self.uid && meta.uid() != 0) || meta.mode() & 0o022 != 0 {
                return Err(format!(
                    "{} must belong to {} and not be writable by group or others",
                    path.display(),
                    self.name
                ));
            }
        }
        let content =
            std::fs::read_to_string(&keys).map_err(|e| format!("{}: {e}", keys.display()))?;
        if !content.lines().any(|line| holds_key(line, key)) {
            return Err(format!(
                "{} does not hold the Gateway's key",
                keys.display()
            ));
        }
        Ok(())
    }
}

/// Whether one `authorized_keys` line, options and all, holds `key`.
fn holds_key(line: &str, key: &(String, String)) -> bool {
    let fields: Vec<&str> = line.split_ascii_whitespace().collect();
    fields
        .windows(2)
        .any(|pair| pair[0] == key.0 && pair[1] == key.1)
}

/// The sudo rule node:add writes: `<user> ALL=(ALL) NOPASSWD: ALL`.
fn check_sudo_rule(path: &Path, user: &str) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if content.trim_end() != format!("{user} ALL=(ALL) NOPASSWD: ALL") {
        return Err(format!(
            "{} is not the login user's sudo rule",
            path.display()
        ));
    }
    Ok(())
}

/// The sshd commands `close_root_login` needs.
trait Sshd {
    /// `sshd -t`.
    fn test(&self) -> Result<(), String>;
    /// `sshd -T` for a connection by `user`.
    fn effective(&self, user: &str) -> Result<String, String>;
    fn reload(&self) -> Result<(), String>;
}

struct SystemSshd;

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{program}: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "{program} {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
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
struct Owner {
    uid: u32,
    gid: u32,
    mode: u32,
}

impl Owner {
    const ROOT: Self = Self {
        uid: 0,
        gid: 0,
        mode: 0o644,
    };
}

/// Installs the drop-in that closes root login and answers whether it changed anything.
fn close_root_login(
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

    #[test]
    fn checks_the_login_users_key_and_modes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        let keys = home.join(".ssh/authorized_keys");
        std::fs::write(
            &keys,
            "ssh-ed25519 OTHER x\nfrom=\"10.0.0.1\" ssh-ed25519 GW gw\n",
        )
        .unwrap();
        for (path, mode) in [(&home, 0o755), (&home.join(".ssh"), 0o700), (&keys, 0o600)] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        let account = Account {
            name: "orbit".into(),
            uid: unsafe { libc::geteuid() },
            home: home.clone(),
            shell: "/bin/bash".into(),
        };
        let gw = key_fields("ssh-ed25519 GW").unwrap();
        account.check_key_login(&gw).unwrap();
        let missing = key_fields("ssh-ed25519 NOPE").unwrap();
        assert!(
            account
                .check_key_login(&missing)
                .unwrap_err()
                .contains("does not hold")
        );

        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            account
                .check_key_login(&gw)
                .unwrap_err()
                .contains("not be writable")
        );

        let locked = Account {
            shell: "/usr/sbin/nologin".into(),
            ..account
        };
        assert!(
            locked
                .check_key_login(&gw)
                .unwrap_err()
                .contains("no login shell")
        );
    }

    #[test]
    fn reads_passwd_and_sudo_rule() {
        let a = Account::parse("orbit:x:1001:1001::/home/orbit:/bin/bash\n").unwrap();
        assert_eq!(
            (a.uid, a.home.as_path(), a.shell.as_str()),
            (1001, Path::new("/home/orbit"), "/bin/bash")
        );
        assert!(Account::parse("bad").is_none());

        let dir = tempfile::tempdir().unwrap();
        let rule = dir.path().join("orbit-orbit");
        std::fs::write(&rule, "orbit ALL=(ALL) NOPASSWD: ALL\n").unwrap();
        check_sudo_rule(&rule, "orbit").unwrap();
        std::fs::write(&rule, "orbit ALL=(ALL) ALL\n").unwrap();
        assert!(check_sudo_rule(&rule, "orbit").is_err());
    }

    #[test]
    fn validates_params() {
        assert_eq!(
            key_fields("ssh-ed25519 AAAA c"),
            Some(("ssh-ed25519".into(), "AAAA".into()))
        );
        assert_eq!(key_fields("AAAA"), None);
    }
}
