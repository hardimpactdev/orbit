//! The `bus` role: the fleet's message bus as its own service, `<prefix>-bus.service` running the standalone `orbit-bus`
//! build the Hub pins. It listens on the node's own address in the fleet's network and keeps nothing on disk.
//!
//! The Hub sends its config with every order ([`BusRole`]), each time with a new certificate. A restart cuts everybody off
//! for a moment, this agent too, so the node keeps what it runs while that is as good ([`keeps`]) and restarts the service
//! only when its build, config or unit changed. The order's result is not lost: the Hub calls again, and the journal has it.

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use orbit_proto::bus_role::{BusRole, Server};
use orbit_proto::{ActionError, server_binary::BinaryPin};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{Owned, Settings, Step, check, render, server::Build};

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/orbit-bus.service"
));

/// How long a started service has to listen.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// A certificate that ends sooner is replaced, in seconds.
const RENEW: i64 = 30 * 24 * 60 * 60;

/// `<prefix>-bus.service`.
pub fn unit(s: &Settings) -> String {
    format!("{}-bus.service", s.prefix)
}

/// The folder holding one folder per staged build: `/opt/<prefix>/bus`.
fn versions(s: &Settings) -> String {
    format!("{}/bus", s.opt())
}

fn current(s: &Settings) -> String {
    format!("{}/current", versions(s))
}

/// The server's config file. It holds its key, so only root reads it.
pub fn config(s: &Settings) -> String {
    format!("{}/bus.json", s.etc())
}

fn render_unit(s: &Settings) -> String {
    let binary = format!("{}/{}", current(s), orbit_proto::server_binary::BUS);
    render(
        UNIT,
        &[
            ("prefix", &s.prefix),
            ("binary", &binary),
            ("config", &config(s)),
        ],
    )
}

/// The role's plan: the unit file and the running service, for its digest and drift. [`apply`] carries it out, never the
/// step runner.
pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::File {
            owned: Owned::root(check::unit_file(&unit(s)), 0o644),
            content: render_unit(s),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![current(s)],
            reload_when: Vec::new(),
        },
    ]
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove { path: versions(s) },
        Step::Remove { path: config(s) },
    ]
}

/// `<prefix>-bus.service` on the host.
trait Service {
    /// Downloads, checks and links the pinned build and writes the unit; answers whether anything changed.
    fn stage(&mut self, pin: &BinaryPin) -> Result<bool, String>;
    /// Writes the unit for the build that is there; none when there is none.
    fn keep(&mut self) -> Result<Option<bool>, String>;
    /// (Re)starts the unit and waits until it listens on `port`.
    fn start(&mut self, port: u16) -> Result<(), String>;
    /// Starts the unit at every boot, without touching the server that runs.
    fn enable(&mut self) -> Result<(), String>;
    /// Whether the unit runs and listens on `port`.
    fn serving(&mut self, port: u16) -> bool;
    /// Undoes a failed start. With `config` the former config is back; answers whether the former server runs again.
    fn revert(&mut self, config: bool) -> Result<bool, String>;
}

struct SystemService(Build);

impl Service for SystemService {
    fn stage(&mut self, pin: &BinaryPin) -> Result<bool, String> {
        self.0.stage(pin)
    }

    fn keep(&mut self) -> Result<Option<bool>, String> {
        if self.0.linked() {
            self.0.write_unit().map(Some)
        } else {
            Ok(None)
        }
    }

    fn start(&mut self, port: u16) -> Result<(), String> {
        self.0.start()?;
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        while !self.serving(port) {
            if Instant::now() >= deadline {
                return Err(format!("{} does not listen on UDP {port}", self.0.unit()));
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Ok(())
    }

    fn enable(&mut self) -> Result<(), String> {
        self.0.enable()
    }

    fn serving(&mut self, port: u16) -> bool {
        self.0.active() && self.0.owns_port(port, false)
    }

    fn revert(&mut self, config: bool) -> Result<bool, String> {
        if config && !self.0.moved() {
            return self.0.start().map(|()| true);
        }
        self.0.revert()
    }
}

/// Whether the server may go on with the config it `held` at Unix time `now`: it is under the same root, for the same
/// address, and its certificate is good for 30 more days.
fn keeps(held: &Server, sent: &Server, now: i64) -> bool {
    held.root == sent.root
        && held.listen == sent.listen
        && ends_at(&held.certificate).is_some_and(|end| end - now >= RENEW)
}

/// When a PEM certificate ends, in Unix seconds.
fn ends_at(pem: &str) -> Option<i64> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem.as_bytes()).ok()?;
    let certificate = pem.parse_x509().ok()?;
    Some(certificate.validity().not_after.timestamp())
}

fn write_config(path: &Path, bytes: &[u8]) -> Result<(), String> {
    orbit_atomic_file::Publish::new(0o600)
        .create_parent(0o755)
        .write(path, bytes)
        .map_err(|e| format!("bus.config_failed: write {}: {e}", path.display()))
}

/// Brings the server to what the Hub ordered. Answers whether it was (re)started. No error quotes the config.
fn activate(
    service: &mut impl Service,
    path: &Path,
    order: &BusRole,
    now: i64,
) -> Result<bool, String> {
    let staged = match &order.release {
        Some(pin) => {
            pin.validate()
                .map_err(|e| format!("bus.pin_invalid: {e}"))?;
            service
                .stage(pin)
                .map_err(|e| format!("bus.stage_failed: {e}"))?
        }
        None => service
            .keep()
            .map_err(|e| format!("bus.stage_failed: {e}"))?
            .ok_or(
                "bus.binary_missing: the Hub sent no verified orbit-bus build, and this node has none",
            )?,
    };
    let former = fs::read(path).ok().map(Zeroizing::new);
    let held = former
        .as_ref()
        .and_then(|bytes| serde_json::from_slice::<Server>(bytes).ok());
    let kept = held.is_some_and(|held| keeps(&held, &order.server, now));
    if !kept {
        let bytes = serde_json::to_vec(&order.server)
            .map(Zeroizing::new)
            .map_err(|_| "bus.config_failed: the config is no JSON")?;
        write_config(path, &bytes)?;
    }
    let port = order.server.listen.port();
    if !staged && kept && service.serving(port) {
        // A removal that failed halfway may have disabled it.
        service
            .enable()
            .map_err(|e| format!("bus.service_failed: {e}"))?;
        return Ok(false);
    }
    let Err(cause) = service.start(port) else {
        return Ok(true);
    };
    let mut message = format!("bus.service_failed: {cause}");
    let restored = match &former {
        Some(former) => write_config(path, former),
        // The config of a server that never ran holds a key nobody needs.
        None => fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display())),
    };
    if let Err(err) = restored {
        message.push_str(&format!("; the former config could not be restored: {err}"));
    }
    match service.revert(former.is_some()) {
        Ok(true) => message.push_str("; the former orbit-bus runs again"),
        Ok(false) => message.push_str("; the message bus is stopped"),
        Err(err) => message.push_str(&format!("; reverting orbit-bus failed: {err}")),
    }
    tracing::error!(error = %message, "orbit-bus start reverted");
    Err(message)
}

/// `role.add` and `node.converge` for `bus`: installs what the Hub ordered, then writes the role's mark.
///
/// # Errors
/// `bus.config_missing` without an order's config, or the install's error. A failed start puts the former server back.
pub fn apply(
    s: &Settings,
    order: Option<&BusRole>,
    steps: &[Step],
) -> Result<Vec<Value>, ActionError> {
    let order = order.ok_or_else(|| {
        ActionError::coded(
            "bus.config_missing",
            "the order holds no config of the message bus",
        )
    })?;
    let build = Build::new(
        orbit_proto::server_binary::BUS,
        unit(s),
        render_unit(s),
        versions(s),
    );
    let now = chrono::Utc::now().timestamp();
    let started = activate(&mut SystemService(build), Path::new(&config(s)), order, now).map_err(
        |message| {
            let code = message.split(": ").next().unwrap_or_default().to_owned();
            ActionError::from(message).with_code(code)
        },
    )?;
    crate::executor::role::record_applied(s, "bus", &check::plan_digest(steps))
        .map_err(ActionError::from)?;
    Ok(vec![
        json!({"step": format!("{} install", unit(s)), "changed": started}),
    ])
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use orbit_proto::bus_role::Key;

    use super::*;

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 24 * 60 * 60;

    /// The server as the last start left it.
    #[derive(Default)]
    struct Fake {
        build: Option<String>,
        starts: usize,
        running: bool,
        enabled: bool,
        fails: bool,
        reverted: Option<bool>,
    }

    impl Service for Fake {
        fn stage(&mut self, pin: &BinaryPin) -> Result<bool, String> {
            Ok(self.build.replace(pin.commit.clone()).as_ref() != Some(&pin.commit))
        }

        fn keep(&mut self) -> Result<Option<bool>, String> {
            Ok(self.build.as_ref().map(|_| false))
        }

        fn start(&mut self, _: u16) -> Result<(), String> {
            self.starts += 1;
            self.running = !self.fails;
            self.enabled = true;
            if self.fails {
                Err("no socket".into())
            } else {
                Ok(())
            }
        }

        fn enable(&mut self) -> Result<(), String> {
            self.enabled = true;
            Ok(())
        }

        fn serving(&mut self, _: u16) -> bool {
            self.running
        }

        fn revert(&mut self, config: bool) -> Result<bool, String> {
            self.reverted = Some(config);
            Ok(config)
        }
    }

    fn server(serial: u8, days: i64, listen: &str) -> Server {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["10.6.0.1".to_owned()]).unwrap();
        params.serial_number = Some(vec![serial].into());
        let end = std::time::SystemTime::UNIX_EPOCH
            + Duration::from_secs(u64::try_from(NOW + days * DAY).unwrap());
        params.not_after = end.into();
        Server {
            certificate: params.self_signed(&key).unwrap().pem(),
            key: Key("hunter2".into()),
            root: "root".into(),
            listen: listen.parse().unwrap(),
        }
    }

    fn order(commit: Option<char>, server: &Server) -> BusRole {
        BusRole {
            release: commit.map(|c| BinaryPin {
                commit: c.to_string().repeat(40),
                sha256: "b".repeat(64),
                url: "https://hub.orbit/orbit-bus".into(),
            }),
            server: server.clone(),
        }
    }

    fn held(path: &Path) -> Server {
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn the_node_keeps_its_certificate_while_it_is_as_good_and_restarts_only_on_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("orbit/bus.json");
        let mut service = Fake::default();
        let here = "10.6.0.1:4470";
        let first = server(1, 90, here);
        let mut run = |order: &BusRole, now| {
            let started = activate(&mut service, &path, order, now).unwrap();
            assert!(service.running);
            (started, held(&path))
        };
        assert_eq!(run(&order(Some('a'), &first), NOW), (true, first.clone()));
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        // Every order brings another certificate.
        let second = server(2, 90, here);
        for commit in [Some('a'), None] {
            assert_eq!(run(&order(commit, &second), NOW), (false, first.clone()));
        }
        // A new build restarts the server with the config it has.
        assert_eq!(run(&order(Some('c'), &second), NOW), (true, first.clone()));
        // The certificate ends in 29 days.
        let later = NOW + 61 * DAY;
        assert_eq!(run(&order(None, &second), later), (true, second.clone()));
        let elsewhere = server(3, 200, "10.6.0.9:4470");
        assert_eq!(run(&order(None, &elsewhere), NOW), (true, elsewhere));
        let mut other_root = server(4, 200, "10.6.0.9:4470");
        other_root.root = "another".into();
        assert_eq!(run(&order(None, &other_root), NOW), (true, other_root));
    }

    /// The Hub sends the role again after a removal that failed between disabling and stopping the unit.
    #[test]
    fn a_disabled_server_that_still_runs_is_enabled_and_not_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus.json");
        let mut service = Fake::default();
        let order = order(Some('a'), &server(1, 90, "10.6.0.1:4470"));
        activate(&mut service, &path, &order, NOW).unwrap();
        service.enabled = false;
        assert_eq!(activate(&mut service, &path, &order, NOW), Ok(false));
        assert!(service.enabled && service.running);
        assert_eq!(service.starts, 1);
    }

    #[test]
    fn without_any_build_nothing_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus.json");
        let mut service = Fake::default();
        let order = order(None, &server(1, 90, "10.6.0.1:4470"));
        let error = activate(&mut service, &path, &order, NOW).unwrap_err();
        assert!(error.starts_with("bus.binary_missing: "), "{error}");
        assert!(!path.exists() && service.starts == 0);
        let error = apply(&super::super::tests::settings("orbit"), None, &[]).unwrap_err();
        assert_eq!(error.code(), "bus.config_missing");
    }

    #[test]
    fn a_server_that_does_not_start_leaves_the_former_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus.json");
        let mut service = Fake::default();
        let first = server(1, 90, "10.6.0.1:4470");
        activate(&mut service, &path, &order(Some('a'), &first), NOW).unwrap();
        service.fails = true;
        let moved = order(None, &server(2, 90, "10.6.0.9:4470"));
        let error = activate(&mut service, &path, &moved, NOW).unwrap_err();
        assert!(error.starts_with("bus.service_failed: "), "{error}");
        assert!(!error.contains("hunter2"));
        assert_eq!(service.reverted, Some(true));
        assert_eq!(held(&path), first);

        // A first install that fails leaves no key behind.
        let path = dir.path().join("first/bus.json");
        let mut service = Fake {
            fails: true,
            ..Fake::default()
        };
        activate(&mut service, &path, &order(Some('a'), &first), NOW).unwrap_err();
        assert_eq!(service.reverted, Some(false));
        assert!(!path.exists());
    }

    #[test]
    fn the_unit_names_its_build_and_config_and_removal_takes_all_of_it() {
        let s = super::super::tests::settings("orbit-alt");
        let text = render_unit(&s);
        assert!(text.contains("ExecStart=/opt/orbit-alt/bus/current/orbit-bus\n"));
        assert!(text.contains("Environment=ORBIT_BUS_CONFIG=/etc/orbit-alt/bus.json\n"));
        assert!(!text.contains("StateDirectory"));
        let removed = uninstall(&s);
        for path in ["/opt/orbit-alt/bus", "/etc/orbit-alt/bus.json"] {
            assert!(
                removed.contains(&Step::Remove { path: path.into() }),
                "{path}"
            );
        }
        assert!(super::super::packages("bus", &s).is_empty());
    }
}
