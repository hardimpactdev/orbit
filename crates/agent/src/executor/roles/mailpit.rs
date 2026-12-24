//! Mailpit, where every development Instance's mail ends up.
//!
//! The fleet runs one, on the node that holds `mail-dev`: the release Tool `mailpit` from its pinned upstream tarball,
//! as `<prefix>-mailpit.service`:
//!
//! - SMTP on the node's WireGuard address at port 1025, never a wildcard or public address. The address is read when the
//!   role runs and written into `/etc/<prefix>/mailpit.env` ([`Bind`]).
//! - The web UI and API on the node's loopback at port 8025. The Gateway records the private Route `mailpit.<suffix>` for
//!   it, which the node's Caddy serves like any other.
//!
//! An `app-dev` node installs none. Its containers' loopback mail proxies forward to the holder, and [`Files`] is what the
//! node knows about it: the target it last switched to, and the Mailpit the node still runs itself when it has not
//! switched yet (each `app-dev` node had its own before `mail-dev`).

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use orbit_proto::{MAILPIT_SMTP_PORT, MAILPIT_UI_PORT, MailTarget};
use serde::{Deserialize, Serialize};

use super::{Owned, Settings, Step, caddy, pins, render};

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/mailpit.service"
));
const SMTP_KEY: &str = "MP_SMTP_BIND_ADDR";

/// The release Tool's package name: `/opt/<prefix>/tools/mailpit`, linked at `/opt/<prefix>/tools/bin/mailpit`.
pub const PACKAGE: &str = "mailpit";
/// The role that runs the fleet's Mailpit.
pub const ROLE: &str = "mail-dev";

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

/// What an `app-dev` node keeps about where its development mail goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The fleet Mailpit the node switched to, or is switching to ([`Stored`]).
    target: PathBuf,
    /// A Mailpit's settings on this node: the holder's, or the node's own from before the fleet one.
    environment: PathBuf,
    /// The `mail-dev` role mark: this node's Mailpit is the fleet's.
    holder: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    #[serde(flatten)]
    pub target: MailTarget,
    /// Every running container uses the target, and the node's own Mailpit is gone.
    pub switched: bool,
}

impl Files {
    pub fn of(s: &Settings) -> Self {
        Self {
            target: format!("{}/mail-target.json", s.state).into(),
            environment: environment_file(s).into(),
            holder: format!("{}/{ROLE}", s.role_marks()).into(),
        }
    }

    #[cfg(test)]
    pub fn in_folder(dir: &std::path::Path) -> Self {
        Self {
            target: dir.join("mail-target.json"),
            environment: dir.join("mailpit.env"),
            holder: dir.join(ROLE),
        }
    }

    pub fn stored(&self) -> Option<Stored> {
        serde_json::from_slice(&std::fs::read(&self.target).ok()?).ok()
    }

    pub fn store(&self, target: MailTarget, switched: bool) -> Result<(), String> {
        let bytes = serde_json::to_vec(&Stored { target, switched })
            .map_err(|e| format!("encode the mail target: {e}"))?;
        orbit_atomic_file::publish_file_if_changed(&self.target, &bytes, 0o600)
            .map(drop)
            .map_err(|e| format!("write {}: {e}", self.target.display()))
    }

    /// Forgets the target with the `app-dev` role.
    pub fn forget(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.target) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(format!("remove {}: {e}", self.target.display()))
            }
            _ => Ok(()),
        }
    }

    /// Whether this node runs the fleet's Mailpit.
    pub fn holds(&self) -> bool {
        self.holder.exists()
    }

    /// The SMTP listener of the Mailpit an `app-dev` node still runs for itself, where its settings file put it.
    pub fn own(&self) -> Option<MailTarget> {
        if self.holds() {
            return None;
        }
        let bound: SocketAddrV4 = std::fs::read_to_string(&self.environment)
            .ok()?
            .lines()
            .find_map(|line| line.strip_prefix(SMTP_KEY)?.strip_prefix('='))?
            .parse()
            .ok()?;
        Some(MailTarget {
            address: *bound.ip(),
            port: bound.port(),
        })
    }

    /// Where this node's containers send their mail now. A node without one never had a Mailpit to use.
    pub fn current(&self) -> Option<MailTarget> {
        self.stored().map(|s| s.target).or_else(|| self.own())
    }

    /// The target the node finished switching to.
    pub fn switched(&self) -> Option<MailTarget> {
        self.stored().filter(|s| s.switched).map(|s| s.target)
    }

    /// What the guard ACL opens for mail: the stored target, and the node's own Mailpit until it is gone.
    pub fn open(&self) -> Vec<MailTarget> {
        let mut all: Vec<_> = self
            .stored()
            .map(|s| s.target)
            .into_iter()
            .chain(self.own())
            .collect();
        all.dedup();
        all
    }
}

/// Whether an SMTP server greets at `target` within `wait`.
pub fn answers(target: MailTarget, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    let address = SocketAddrV4::new(target.address, target.port).into();
    loop {
        let greeted = TcpStream::connect_timeout(&address, Duration::from_secs(3))
            .and_then(|mut stream| {
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut code = [0; 3];
                stream.read_exact(&mut code)?;
                Ok(code == *b"220")
            })
            .unwrap_or(false);
        if greeted || Instant::now() >= deadline {
            return greeted;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// What [`Step::MailpitBind`] needs: the WireGuard interface whose address SMTP listens on, and the settings file it
/// writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Bind {
    pub interface: String,
    pub prefix: String,
    pub database: String,
    pub file: Owned,
}

impl Bind {
    /// The node's WireGuard address, the only one SMTP listens on.
    pub fn target(&self) -> Result<MailTarget, String> {
        let address = orbit_agent_vpn::Host::system(&self.interface, &self.prefix)
            .address()
            .map_err(|e| format!("read the address of {}: {e}", self.interface))?
            .ok_or_else(|| format!("{} has no IPv4 address", self.interface))?
            .ip;
        bindable(address).map(|address| MailTarget {
            address,
            port: MAILPIT_SMTP_PORT,
        })
    }
}

/// Refuses an address that would put SMTP outside the private network: a wildcard, loopback or public one.
fn bindable(address: Ipv4Addr) -> Result<Ipv4Addr, String> {
    let [a, b, ..] = address.octets();
    let shared = a == 100 && (64..128).contains(&b);
    if address.is_private() || shared {
        Ok(address)
    } else {
        Err(format!(
            "Mailpit only listens on a private WireGuard address, not {address}"
        ))
    }
}

/// The settings file for SMTP on `smtp`. Any SMTP login is accepted, so a Project whose `.env` keeps placeholder
/// credentials still delivers here.
pub fn environment(bind: &Bind, smtp: MailTarget) -> String {
    format!(
        "# Managed by Orbit. The mail-dev role rewrites this file from the address of {interface}.\n\
         {SMTP_KEY}={smtp}\n\
         MP_UI_BIND_ADDR=127.0.0.1:{MAILPIT_UI_PORT}\n\
         MP_DATABASE={database}/mailpit.db\n\
         MP_SMTP_AUTH_ACCEPT_ANY=true\n\
         MP_SMTP_AUTH_ALLOW_INSECURE=true\n\
         MP_DISABLE_VERSION_CHECK=true\n",
        interface = bind.interface,
        database = bind.database,
    )
}

/// `mail-dev`: Caddy for the UI's Route, and Mailpit. The role is installed only once both listeners answer.
pub fn install(s: &Settings) -> Vec<Step> {
    let user = user(s);
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let file = environment_file(s);
    let binary = binary(s);
    let bind = Bind {
        interface: s.wireguard_interface().to_owned(),
        prefix: s.prefix.clone(),
        database: data(s),
        file: Owned::new(file.clone(), "root", &user, 0o640),
    };
    let mut steps = caddy::install(s);
    steps.extend([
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
        Step::MailpitBind(bind.clone()),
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
        Step::MailpitAnswers(bind),
        Step::WaitHttp {
            url: format!("http://127.0.0.1:{MAILPIT_UI_PORT}/"),
            secs: 30,
        },
    ]);
    steps
}

/// Removes the node's Mailpit, the fleet's or its own, with the mail it holds.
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
    ]
}

#[cfg(test)]
pub(in crate::executor) mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    pub fn target(address: &str, port: u16) -> MailTarget {
        MailTarget {
            address: address.parse().unwrap(),
            port,
        }
    }

    /// A node that still runs its own Mailpit at `bound`, as the per-node install wrote its settings.
    pub fn own_mailpit(dir: &std::path::Path, bound: &str) {
        std::fs::write(
            dir.join("mailpit.env"),
            format!(
                "# Managed by Orbit.\nMP_SMTP_BIND_ADDR={bound}\nMP_UI_BIND_ADDR=127.0.0.1:8125\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn the_holder_binds_smtp_to_its_wireguard_address_and_the_ui_to_loopback() {
        let steps = install(&settings("orbit-alt"));
        let bind = steps
            .iter()
            .find_map(|st| match st {
                Step::MailpitBind(b) => Some(b.clone()),
                _ => None,
            })
            .expect("a bind step");
        assert_eq!(bind.interface, "orbit-alt");
        assert_eq!(bind.file.path, "/etc/orbit-alt/mailpit.env");
        let env = environment(&bind, target("10.44.0.17", 1025));
        assert!(env.contains("\nMP_SMTP_BIND_ADDR=10.44.0.17:1025\n"));
        assert!(env.contains("\nMP_UI_BIND_ADDR=127.0.0.1:8025\n"));
        assert!(env.contains("\nMP_DATABASE=/var/lib/orbit-alt/mailpit/mailpit.db\n"));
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
        assert!(unit.contains("\nExecStart=/opt/orbit-alt/tools/bin/mailpit\n"));
        assert!(unit.contains("\nUser=orbit-alt-mailpit\n"));
        assert!(unit.contains("\nEnvironmentFile=/etc/orbit-alt/mailpit.env\n"));
        // The tunnel may come up after the unit: it restarts until it binds, and no start limit stops that.
        assert!(unit.contains("\nStartLimitIntervalSec=0\n"), "{unit}");
        assert!(unit.contains("\nRestart=always\n"), "{unit}");
        let service = Step::Service {
            unit: "orbit-alt-mailpit.service".into(),
            restart_when: vec![
                "/etc/orbit-alt/mailpit.env".into(),
                "/opt/orbit-alt/tools/bin/mailpit".into(),
            ],
            reload_when: vec![],
        };
        // The role is active only after its SMTP answered; its Caddy serves the UI's Route.
        let at = |step: &Step| steps.iter().position(|st| st == step).expect("the step");
        assert!(at(&service) < at(&Step::MailpitAnswers(bind)));
        assert!(steps.iter().any(|st| matches!(st,
            Step::Service { unit, .. } if unit == "orbit-alt-caddy.service")));
    }

    #[test]
    fn mailpit_never_binds_a_wildcard_loopback_or_public_address() {
        for refused in ["0.0.0.0", "127.0.0.1", "203.0.113.7", "100.63.0.1"] {
            assert!(bindable(refused.parse().unwrap()).is_err(), "{refused}");
        }
        for allowed in ["10.44.0.17", "192.168.6.2", "100.64.0.3"] {
            assert!(bindable(allowed.parse().unwrap()).is_ok(), "{allowed}");
        }
    }

    #[test]
    fn a_node_uses_its_own_mailpit_until_it_stores_the_fleets() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        assert_eq!((files.current(), files.open()), (None, vec![]));

        // The port comes from the running Mailpit's own settings, whatever the Gateway's settings hold.
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let own = target("10.253.0.1", 1125);
        assert_eq!((files.own(), files.current()), (Some(own), Some(own)));
        assert_eq!((files.open(), files.switched()), (vec![own], None));

        let fleet = target("10.44.0.17", 1025);
        files.store(fleet, false).unwrap();
        assert_eq!((files.current(), files.switched()), (Some(fleet), None));
        assert_eq!(files.open(), [fleet, own]);

        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files.store(fleet, true).unwrap();
        assert_eq!(files.switched(), Some(fleet));
        assert_eq!(files.open(), [fleet]);
        files.forget().unwrap();
        files.forget().unwrap();
        assert_eq!(files.current(), None);
    }

    #[test]
    fn the_holders_mailpit_is_never_a_nodes_own() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        own_mailpit(dir.path(), "10.44.0.17:1025");
        std::fs::write(dir.path().join(ROLE), "digest").unwrap();
        assert!(files.holds());
        assert_eq!(files.own(), None);
    }

    #[test]
    fn only_an_smtp_greeting_counts_as_an_answer() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let at = target("127.0.0.1", listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            for greeting in ["554 no\r\n", "220 mailpit\r\n"] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.write_all(greeting.as_bytes()).unwrap();
            }
        });
        assert!(!answers(at, Duration::ZERO));
        assert!(answers(at, Duration::ZERO));
        server.join().unwrap();
        assert!(!answers(at, Duration::ZERO), "nothing listens any more");
    }
}
