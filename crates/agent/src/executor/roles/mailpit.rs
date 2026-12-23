//! The fleet mail-dev role binds SMTP to its WireGuard address and the UI to loopback.
use super::{Owned, Settings, Step, pins, render};
use orbit_proto::{MailpitTarget, role_settings::DEFAULT_MAILPIT_UI_PORT};
use std::io::Read;
use std::net::{Ipv4Addr, TcpStream};
use std::time::Duration;

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/mailpit.service"
));

/// The release Tool's package name: `/opt/<prefix>/tools/mailpit`, linked at `/opt/<prefix>/tools/bin/mailpit`.
pub const PACKAGE: &str = "mailpit";

pub fn user(s: &Settings) -> String {
    format!("{}-mailpit", s.prefix)
}

pub fn unit(s: &Settings) -> String {
    format!("{}-mailpit.service", s.prefix)
}

/// The settings file the unit reads: both addresses and the database.
pub fn environment_file(s: &Settings) -> String {
    format!("{}/mailpit.env", s.etc())
}

/// Mailpit's data folder, which holds its database.
pub fn data(s: &Settings) -> String {
    format!("{}/mailpit", s.lib())
}

/// The release Tool's link, which the unit runs.
pub fn binary(s: &Settings) -> String {
    format!("{}/tools/bin/{PACKAGE}", s.opt())
}

/// The holder's bind comes from its enrolled WireGuard identity in the sealed order.
/// Store it separately from the app-dev proxy target on Nodes with both roles.
pub fn binding(s: &Settings) -> Option<MailpitTarget> {
    std::fs::read_to_string(format!("{}/mailpit-bind", s.state))
        .ok()?
        .parse()
        .ok()
        .and_then(MailpitTarget::new)
}

pub fn configure(s: &Settings, target: Option<MailpitTarget>) -> Result<(), String> {
    let target = target
        .filter(|t| t.valid())
        .ok_or("mail-dev requires a private WireGuard IPv4 address")?;
    configure_at(
        s,
        target,
        std::path::Path::new(&environment_file(s)),
        &std::path::Path::new("/etc/systemd/system").join(unit(s)),
    )
}

fn configure_at(
    s: &Settings,
    target: MailpitTarget,
    env: &std::path::Path,
    unit: &std::path::Path,
) -> Result<(), String> {
    let current = binding(s);
    // The fleet install records its bind before writing either shared path, also on
    // partial installs. Without that record these files belong to the bridge listener.
    if current.is_none()
        && (env.try_exists().map_err(|e| e.to_string())?
            || unit.try_exists().map_err(|e| e.to_string())?)
    {
        return Err(
            "Converge app-dev against another mail-dev holder before replacing the local Mailpit."
                .into(),
        );
    }
    if current != Some(target) {
        super::write_private(
            &s.state,
            &format!("{}/mailpit-bind", s.state),
            target.address.to_string().as_bytes(),
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bind {
    pub address: Option<Ipv4Addr>,
    pub database: String,
    pub file: Owned,
}

impl Bind {
    pub fn environment(&self) -> Result<String, String> {
        environment(self, self.address)
    }
}

fn environment(bind: &Bind, address: Option<Ipv4Addr>) -> Result<String, String> {
    let target = address
        .and_then(MailpitTarget::new)
        .ok_or("mail-dev requires a private WireGuard IPv4 address")?;
    Ok(format!(
        "# Managed by Orbit.\n\
         MP_SMTP_BIND_ADDR={address}:{smtp}\n\
         MP_UI_BIND_ADDR=127.0.0.1:{DEFAULT_MAILPIT_UI_PORT}\n\
         MP_DATABASE={database}/mailpit.db\n\
         MP_SMTP_AUTH_ACCEPT_ANY=true\n\
         MP_SMTP_AUTH_ALLOW_INSECURE=true\n\
         MP_DISABLE_VERSION_CHECK=true\n",
        address = target.address,
        smtp = target.port,
        database = bind.database,
    ))
}

/// Require an SMTP greeting, not merely an open TCP port.
pub fn answers(target: MailpitTarget) -> bool {
    if !target.valid() {
        return false;
    }
    let timeout = Duration::from_secs(3);
    let Ok(mut stream) = TcpStream::connect_timeout(&(target.address, target.port).into(), timeout)
    else {
        return false;
    };
    let mut greeting = [0; 4];
    stream.set_read_timeout(Some(timeout)).is_ok()
        && stream.read_exact(&mut greeting).is_ok()
        && matches!(&greeting, b"220 " | b"220-")
}

/// During a switch the guard keeps the previous listener until every running guest has moved.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct State {
    pub target: MailpitTarget,
    pub previous: Option<MailpitTarget>,
    pub ready: bool,
    /// A guest skipped setup after cutover. Keep the final guard and rebind target.
    #[serde(default)]
    pub proxies_pending: bool,
}

impl State {
    pub fn load(dir: &str) -> Option<Self> {
        let state: Self =
            serde_json::from_slice(&std::fs::read(format!("{dir}/mailpit-target.json")).ok()?)
                .ok()?;
        state.target.valid().then_some(Self {
            previous: state.previous.filter(|p| p.valid()),
            ..state
        })
    }

    pub fn save(self, dir: &str) -> Result<(), String> {
        let bytes = serde_json::to_vec(&self).map_err(|e| e.to_string())?;
        super::write_private(dir, &format!("{dir}/mailpit-target.json"), &bytes)
    }
}

pub fn applied(s: &Settings) -> Option<MailpitTarget> {
    let state = State::load(&s.state)?;
    (state.ready && !state.proxies_pending).then_some(state.target)
}

/// A missing or staged target already causes ordinary convergence to retry.
/// Serialize with the guest scan so it cannot clear a concurrent skip.
pub fn defer_proxies(s: &Settings) -> Result<(), String> {
    let _lock = crate::executor::role::lock(s)?;
    if let Some(mut state) = State::load(&s.state)
        && state.ready
        && !state.proxies_pending
    {
        state.proxies_pending = true;
        state.save(&s.state)?;
    }
    Ok(())
}

/// A pre-cutover listener can have a nonstandard port. Keep only the actual bridge bind.
pub fn local_port(path: &str, gateway: Ipv4Addr) -> Option<u16> {
    let env = std::fs::read_to_string(path).ok()?;
    let bind: std::net::SocketAddrV4 = env
        .lines()
        .find_map(|line| line.strip_prefix("MP_SMTP_BIND_ADDR="))?
        .parse()
        .ok()?;
    (*bind.ip() == gateway && bind.port() != 0).then_some(bind.port())
}

/// Persist the new target for rebind. A retry preserves the prior grant until all guests move.
fn stage_target(s: &Settings, target: MailpitTarget) -> Result<State, String> {
    let old = State::load(&s.state);
    if let Some(state) = old.filter(|o| o.target == target) {
        return Ok(state);
    }
    let staged = State {
        target,
        previous: old.map(|o| o.target),
        ready: false,
        proxies_pending: false,
    };
    staged.save(&s.state)?;
    Ok(staged)
}

/// A skipped create or repair must remain visible even if the same holder returns.
pub fn instance_target(
    s: &Settings,
    desired: Option<MailpitTarget>,
    healthy: impl FnOnce(MailpitTarget) -> bool,
) -> Result<Option<MailpitTarget>, String> {
    let Some(target) = desired.filter(|t| healthy(*t)) else {
        defer_proxies(s)?;
        return Ok(None);
    };
    if State::load(&s.state).is_none_or(|state| !state.ready || state.target != target) {
        let _lock = crate::executor::role::lock(s)?;
        stage(s, target)?;
    }
    Ok(Some(target))
}

pub fn stage(s: &Settings, target: MailpitTarget) -> Result<(), String> {
    stage_target(s, target)?;
    sync_guard(s, None)
}

fn sync_guard(s: &Settings, final_target: Option<MailpitTarget>) -> Result<(), String> {
    use super::{access, runtime::Flavor};
    let address = access::bridge_gateway(s)?.ok_or("missing development bridge")?;
    let guard = final_target
        .map(access::Guard::Cutover)
        .unwrap_or_else(|| access::guard(s, Flavor::Development));
    access::guard_ensure(&access::guard_acl(s), &guard, address)?;
    Ok(())
}

/// Only app-dev calls this under the role lock. An interrupted switch stays retryable.
pub fn converge(s: &Settings, target: Option<MailpitTarget>) -> Result<bool, String> {
    converge_with(
        s,
        target,
        answers,
        |to| sync_guard(s, to),
        |to| crate::executor::instance::sync_mail(s, to),
        || super::run(&uninstall(s)).map(|_| ()),
    )
}

fn converge_with(
    s: &Settings,
    desired: Option<MailpitTarget>,
    healthy: impl FnOnce(MailpitTarget) -> bool,
    guard: impl Fn(Option<MailpitTarget>) -> Result<(), String>,
    retarget: impl FnOnce(MailpitTarget) -> Result<bool, String>,
    retire: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let Some(target) = desired.filter(|t| t.valid() && healthy(*t)) else {
        return Ok(false);
    };
    let state = stage_target(s, target)?;
    guard(None)?;
    if !retarget(target)? {
        return Ok(false);
    }
    if !std::path::Path::new(&s.role_marks())
        .join("mail-dev")
        .exists()
        && (!state.ready
            || std::path::Path::new(&environment_file(s)).exists()
            || std::path::Path::new("/etc/systemd/system")
                .join(unit(s))
                .exists())
    {
        retire()?;
    }
    if !state.ready {
        // Never advertise completion to the Gateway before the narrow ACL is installed.
        guard(Some(target))?;
    }
    if !state.ready || state.proxies_pending {
        State {
            target,
            previous: None,
            ready: true,
            proxies_pending: false,
        }
        .save(&s.state)?;
    }
    Ok(true)
}

pub fn install(s: &Settings) -> Vec<Step> {
    let effective = s.effective();
    let s = &effective;
    let user = user(s);
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let file = environment_file(s);
    let binary = binary(s);
    vec![
        Step::User {
            name: user.clone(),
            home: data(s),
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(data(s), &user, &user, 0o750)),
        Step::Release {
            prefix: s.prefix.clone(),
            package: PACKAGE.into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::MAILPIT_TARBALL,
            source: "mailpit".into(),
        },
        Step::MailpitBind(Bind {
            address: binding(s).map(|t| t.address),
            database: data(s),
            file: Owned::new(file.clone(), "root", &user, 0o640),
        }),
        Step::File {
            owned: Owned::root(unit_path, 0o644),
            content: render(UNIT, &[("prefix", &s.prefix), ("mailpit", &binary)]),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![file, binary],
            reload_when: vec![],
        },
    ]
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove {
            path: environment_file(s),
        },
        Step::Remove { path: binary(s) },
        Step::Remove {
            path: format!("{}/tools/{PACKAGE}", s.opt()),
        },
        Step::Remove { path: data(s) },
        Step::RemoveUser { name: user(s) },
        // Keep ownership through an interrupted removal so a retry can finish it.
        Step::Remove {
            path: format!("{}/mailpit-bind", s.state),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn an_interrupted_cutover_retries_before_advertising_the_new_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-test");
        s.state = dir.path().display().to_string();
        let first = MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 8)).unwrap();
        let next = MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 9)).unwrap();
        State {
            target: first,
            previous: None,
            ready: true,
            proxies_pending: false,
        }
        .save(&s.state)
        .unwrap();
        for desired in [None, Some(next)] {
            assert!(
                !converge_with(
                    &s,
                    desired,
                    |_| false,
                    |_| panic!(),
                    |_| panic!(),
                    || panic!()
                )
                .unwrap()
            );
            assert_eq!(applied(&s), Some(first));
        }
        let staged = State {
            target: next,
            previous: Some(first),
            ready: false,
            proxies_pending: false,
        };
        let attempt = |complete, fail_acl| {
            let retired = std::cell::Cell::new(false);
            converge_with(
                &s,
                Some(next),
                |_| true,
                |target| {
                    assert_eq!(State::load(&s.state), Some(staged));
                    assert_eq!(target.is_some(), retired.get());
                    if target.is_some() && fail_acl {
                        return Err("acl failed".into());
                    }
                    Ok(())
                },
                |target| {
                    assert_eq!(target, next);
                    assert!(!retired.get());
                    Ok(complete)
                },
                || {
                    assert!(complete);
                    retired.set(true);
                    Ok(())
                },
            )
        };
        assert!(!attempt(false, false).unwrap());
        assert_eq!(State::load(&s.state), Some(staged));
        assert!(attempt(true, true).is_err());
        assert_eq!(applied(&s), None);
        assert!(attempt(true, false).unwrap());
        let done = State {
            target: next,
            previous: None,
            ready: true,
            proxies_pending: false,
        };
        assert_eq!(State::load(&s.state), Some(done));
        assert!(
            converge_with(
                &s,
                Some(next),
                |_| true,
                |to| {
                    assert!(to.is_none());
                    Ok(())
                },
                |_| Ok(true),
                || panic!("already retired")
            )
            .unwrap()
        );
        assert_eq!(State::load(&s.state), Some(done));
        assert!(!converge(&s, None).unwrap());
        assert_eq!(applied(&s), Some(next));
    }

    #[test]
    fn skipped_guest_retries_on_the_same_holder_without_repeating_cutover() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-test");
        s.state = dir.path().display().to_string();
        let target = MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 9)).unwrap();
        // An already converged node, including a target saved before pending work was tracked.
        std::fs::write(
            dir.path().join("mailpit-target.json"),
            serde_json::json!({"target":target,"ready":true}).to_string(),
        )
        .unwrap();
        assert_eq!(applied(&s), Some(target));
        assert_eq!(instance_target(&s, Some(target), |_| false).unwrap(), None);
        let pending = State::load(&s.state).unwrap();
        assert!(pending.ready && pending.proxies_pending);
        assert_eq!(pending.target, target);
        assert_eq!(applied(&s), None);

        // A later successful create cannot acknowledge work for the skipped guest.
        assert_eq!(
            instance_target(&s, Some(target), |_| true).unwrap(),
            Some(target)
        );
        let retry = |healthy, complete| {
            converge_with(
                &s,
                Some(target),
                |_| healthy,
                |to| {
                    assert!(to.is_none());
                    Ok(())
                },
                |to| {
                    assert!(healthy);
                    assert_eq!(to, target);
                    assert_eq!(applied(&s), None);
                    Ok(complete)
                },
                || panic!("the bridge listener was already retired"),
            )
            .unwrap()
        };
        assert!(!retry(false, false));
        assert!(!retry(true, false));
        assert_eq!(State::load(&s.state), Some(pending));
        assert!(retry(true, true));
        assert_eq!(applied(&s), Some(target));
    }

    #[test]
    fn stale_or_non_private_target_files_cannot_be_used_for_rebind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mailpit-target.json");
        for bad in [
            "stale",
            r#"{"target":{"address":"0.0.0.0","port":1025},"ready":true}"#,
            r#"{"target":{"address":"10.44.0.9","port":8025},"ready":true}"#,
        ] {
            std::fs::write(&path, bad).unwrap();
            assert!(State::load(dir.path().to_str().unwrap()).is_none());
        }
    }

    #[test]
    fn the_holder_cannot_replace_the_bridge_listener_before_cutover() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-test");
        s.state = dir.path().display().to_string();
        let env = dir.path().join("mailpit.env");
        let unit = dir.path().join(unit(&s));
        let target = MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 9)).unwrap();
        let local = "MP_SMTP_BIND_ADDR=10.253.0.1:1125\n";
        std::fs::write(&env, local).unwrap();
        assert!(configure_at(&s, target, &env, &unit).is_err());
        assert_eq!(binding(&s), None);
        assert_eq!(std::fs::read_to_string(&env).unwrap(), local);
        let remove = || super::super::uninstall("mail-dev", &["app-dev".into()], false, &s);
        assert!(
            remove().is_empty(),
            "clearing a refused role keeps local mail"
        );
        std::fs::remove_file(&env).unwrap();
        std::fs::write(&unit, "local").unwrap();
        assert!(configure_at(&s, target, &env, &unit).is_err());
        assert_eq!(binding(&s), None);
        std::fs::remove_file(&unit).unwrap();
        configure_at(&s, target, &env, &unit).unwrap();
        std::fs::write(&unit, "fleet").unwrap();
        configure_at(&s, target, &env, &unit).unwrap();
        assert_eq!(binding(&s), Some(target));
        assert_eq!(remove(), uninstall(&s));
    }

    #[test]
    fn mailpit_runs_the_release_tool_with_the_wireguard_and_loopback_addresses() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-alt");
        s.state = dir.path().to_str().unwrap().into();
        assert!(configure(&s, None).is_err());
        configure(&s, MailpitTarget::new(Ipv4Addr::new(10, 44, 0, 9))).unwrap();
        let steps = install(&s);
        let bind = steps
            .iter()
            .find_map(|st| match st {
                Step::MailpitBind(b) => Some(b.clone()),
                _ => None,
            })
            .expect("a bind step");
        assert_eq!(bind.address, Some(Ipv4Addr::new(10, 44, 0, 9)));
        assert_eq!(bind.file.path, "/etc/orbit-alt/mailpit.env");
        for address in [
            None,
            Some(Ipv4Addr::UNSPECIFIED),
            Some(Ipv4Addr::LOCALHOST),
            Some(Ipv4Addr::new(8, 8, 8, 8)),
        ] {
            assert!(environment(&bind, address).is_err());
        }
        let env = bind.environment().unwrap();
        assert!(env.contains("MP_SMTP_BIND_ADDR=10.44.0.9:1025\n"));
        assert!(env.contains("MP_UI_BIND_ADDR=127.0.0.1:8025\n"));
        assert!(env.contains("MP_DATABASE=/var/lib/orbit-alt/mailpit/mailpit.db\n"));
        assert!(steps.contains(&Step::Release {
            prefix: "orbit-alt".into(),
            package: "mailpit".into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::MAILPIT_TARBALL,
            source: "mailpit".into(),
        }));
        let unit = steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. } if owned.path.ends_with("mailpit.service") => {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("a unit");
        assert!(unit.contains("ExecStart=/opt/orbit-alt/tools/bin/mailpit\n"));
        assert!(unit.contains("User=orbit-alt-mailpit\n"));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-alt/mailpit.env\n"));
        assert!(unit.contains("\nWants=network-online.target\n"), "{unit}");
        assert!(unit.contains("\nAfter=network-online.target\n"), "{unit}");
        assert!(unit.contains("\nStartLimitIntervalSec=0\n"), "{unit}");
        assert!(unit.contains("\nRestart=always\n"), "{unit}");
        // The service restarts when its settings or its binary change.
        assert!(steps.contains(&Step::Service {
            unit: "orbit-alt-mailpit.service".into(),
            restart_when: vec![
                "/etc/orbit-alt/mailpit.env".into(),
                "/opt/orbit-alt/tools/bin/mailpit".into()
            ],
            reload_when: vec![],
        }));
    }
}
