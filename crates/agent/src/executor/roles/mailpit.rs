//! Mailpit, where every development Instance's mail ends up.
//!
//! The fleet runs one, on the node that holds `mail-dev`: the release Tool `mailpit` from its pinned upstream tarball,
//! as `<prefix>-mail-dev.service`:
//!
//! - SMTP on the node's WireGuard address at port 1025, never a wildcard or public address. The address is read when the
//!   role runs and written into `/etc/<prefix>/mail-dev.env` ([`Bind`]).
//! - The web UI and API on a loopback address of its own, 127.0.0.2:8026. The Hub records the private Route `mailpit.<suffix>` for
//!   it, which the node's Caddy serves like any other.
//!
//! An `app-dev` node installs none. Its containers' loopback mail proxies forward to the holder, and [`Files`] is what the
//! node knows about it. Each `app-dev` node had its own Mailpit before `mail-dev`, as `<prefix>-mailpit.service` with its
//! own settings, data and user. It shares nothing with the fleet's but the Tool, so on a holder that is `app-dev` too it
//! keeps serving until the node's containers have moved ([`uninstall_own`]).

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use orbit_proto::{MAILPIT_SMTP_PORT, MAILPIT_UI, MailTarget};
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

/// The names of one Mailpit on a node: the fleet's ([`ROLE`]) or the node's own ([`PACKAGE`]).
struct Names<'a> {
    s: &'a Settings,
    name: &'static str,
}

impl Names<'_> {
    fn user(&self) -> String {
        format!("{}-{}", self.s.prefix, self.name)
    }

    fn unit(&self) -> String {
        format!("{}-{}.service", self.s.prefix, self.name)
    }

    /// The settings file the unit reads: both addresses and the database.
    fn environment(&self) -> String {
        format!("{}/{}.env", self.s.etc(), self.name)
    }

    /// The folder of its database.
    fn data(&self) -> String {
        format!("{}/{}", self.s.lib(), self.name)
    }

    fn uninstall(&self) -> Vec<Step> {
        vec![
            Step::RemoveUnit { unit: self.unit() },
            Step::Remove {
                path: self.environment(),
            },
            Step::Remove { path: self.data() },
            Step::RemoveUser { name: self.user() },
        ]
    }
}

fn fleet(s: &Settings) -> Names<'_> {
    Names { s, name: ROLE }
}

fn own(s: &Settings) -> Names<'_> {
    Names { s, name: PACKAGE }
}

/// The unit of the Mailpit an `app-dev` node still runs for itself.
pub fn own_unit(s: &Settings) -> String {
    own(s).unit()
}

/// The release Tool's link, which the unit runs.
pub fn binary(s: &Settings) -> String {
    format!("{}/tools/bin/{PACKAGE}", s.opt())
}

/// What an `app-dev` node keeps about where its development mail goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Files {
    /// The fleet Mailpit the node uses or is switching to ([`Stored`]).
    target: PathBuf,
    /// The settings of the node's own Mailpit, while it still runs one.
    environment: PathBuf,
    /// The `mail-dev` role mark.
    holder: PathBuf,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// The fleet Mailpit this node's containers last proved to reach. It stays when the holder goes.
    #[serde(default)]
    pub target: Option<MailTarget>,
    /// The holder a switch or an Instance is trying. The guard ACL opens it, and only containers that proved it use it.
    #[serde(default)]
    pub next: Option<MailTarget>,
    /// No work is outstanding: every running container uses `target`, none was made without a mail path since, and the
    /// node's own Mailpit is gone. The Hub sees only a settled target, so anything else gets another converge.
    #[serde(default)]
    pub settled: bool,
}

impl Files {
    pub fn of(s: &Settings) -> Self {
        Self {
            target: format!("{}/mail-target.json", s.state).into(),
            environment: own(s).environment().into(),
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

    pub fn stored(&self) -> Stored {
        std::fs::read(&self.target)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn store(&self, stored: Stored) -> Result<(), String> {
        let bytes =
            serde_json::to_vec(&stored).map_err(|e| format!("encode the mail target: {e}"))?;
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

    /// Where this node's containers send their mail now: the proven fleet target, else the node's own Mailpit.
    pub fn current(&self) -> Option<MailTarget> {
        self.stored().target.or_else(|| self.own())
    }

    /// Where a container whose proxies point at `installed` belongs, when it wakes, boots or arrives. One that already
    /// moved to the holder a switch is trying proved it, and stays there while others are still pending.
    pub fn target_for(&self, installed: Option<MailTarget>) -> Option<MailTarget> {
        self.stored()
            .next
            .filter(|next| installed == Some(*next))
            .or_else(|| self.current())
    }

    /// The target the node finished switching to.
    pub fn settled(&self) -> Option<MailTarget> {
        let stored = self.stored();
        stored.target.filter(|_| stored.settled)
    }

    /// What the guard ACL opens for mail: the target in use, the one being tried, and the node's own Mailpit until it is
    /// gone.
    pub fn open(&self) -> Vec<MailTarget> {
        let stored = self.stored();
        let mut all = Vec::new();
        for target in [stored.target, stored.next, self.own()]
            .into_iter()
            .flatten()
        {
            if !all.contains(&target) {
                all.push(target);
            }
        }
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
         MP_UI_BIND_ADDR={MAILPIT_UI}\n\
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
    let effective = s.effective();
    let arch = effective.linux_arch();
    let names = fleet(&effective);
    let user = names.user();
    let file = names.environment();
    let binary = binary(&effective);
    let bind = Bind {
        interface: effective.wireguard_interface().to_owned(),
        prefix: effective.prefix.clone(),
        database: names.data(),
        file: Owned::new(file.clone(), "root", &user, 0o640),
    };
    let mut steps = caddy::install(&effective);
    steps.extend([
        Step::User {
            name: user.clone(),
            home: names.data(),
        },
        Step::Dir(Owned::root(effective.etc(), 0o755)),
        Step::Dir(Owned::root(effective.lib(), 0o755)),
        Step::Dir(Owned::new(names.data(), &user, &user, 0o750)),
        Step::Release {
            prefix: effective.prefix.clone(),
            package: PACKAGE.into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::mailpit_tarball(arch),
            source: "mailpit".into(),
        },
        Step::MailpitBind(bind.clone()),
        Step::File {
            owned: Owned::root(format!("/etc/systemd/system/{}", names.unit()), 0o644),
            content: render(
                UNIT,
                &[
                    ("prefix", &effective.prefix),
                    ("user", &user),
                    ("environment", &file),
                    ("mailpit", &binary),
                ],
            ),
            check: None,
        },
        Step::Service {
            unit: names.unit(),
            restart_when: vec![file, binary],
            reload_when: vec![],
        },
        Step::MailpitAnswers(bind),
        Step::WaitHttp {
            url: format!("http://{MAILPIT_UI}/"),
            secs: 30,
        },
    ]);
    steps
}

/// Removes the fleet's Mailpit with the mail it holds. The Tool stays while the node's own Mailpit runs from it.
pub fn uninstall_fleet(s: &Settings, keep_tool: bool) -> Vec<Step> {
    let mut steps = fleet(s).uninstall();
    steps.extend(tool(s, keep_tool));
    steps
}

/// Removes an `app-dev` node's own Mailpit with the mail it holds. The Tool stays on the holder.
pub fn uninstall_own(s: &Settings, keep_tool: bool) -> Vec<Step> {
    let mut steps = own(s).uninstall();
    steps.extend(tool(s, keep_tool));
    steps
}

fn tool(s: &Settings, keep: bool) -> Vec<Step> {
    if keep {
        return Vec::new();
    }
    vec![
        Step::Remove { path: binary(s) },
        Step::Remove {
            path: format!("{}/tools/{PACKAGE}", s.opt()),
        },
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
        assert_eq!(bind.file.path, "/etc/orbit-alt/mail-dev.env");
        let env = environment(&bind, target("10.44.0.17", 1025));
        assert!(env.contains("\nMP_SMTP_BIND_ADDR=10.44.0.17:1025\n"));
        assert!(env.contains("\nMP_UI_BIND_ADDR=127.0.0.2:8026\n"));
        assert!(env.contains("\nMP_DATABASE=/var/lib/orbit-alt/mail-dev/mailpit.db\n"));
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
                Step::File { owned, content, .. } if owned.path.ends_with("mail-dev.service") => {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("a unit");
        assert!(unit.contains("\nExecStart=/opt/orbit-alt/tools/bin/mailpit\n"));
        assert!(unit.contains("\nUser=orbit-alt-mail-dev\n"));
        assert!(unit.contains("\nEnvironmentFile=/etc/orbit-alt/mail-dev.env\n"));
        // The tunnel may come up after the unit: it restarts until it binds, and no start limit stops that.
        assert!(unit.contains("\nStartLimitIntervalSec=0\n"), "{unit}");
        assert!(unit.contains("\nRestart=always\n"), "{unit}");
        let service = Step::Service {
            unit: "orbit-alt-mail-dev.service".into(),
            restart_when: vec![
                "/etc/orbit-alt/mail-dev.env".into(),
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
    fn arm64_install_selects_verified_arm64_mailpit_tarball() {
        let s = settings("orbit-alt").with_role_settings(&orbit_proto::RoleSettings {
            linux_architecture: Some(orbit_proto::role_settings::LinuxArchitecture::Aarch64),
            ..Default::default()
        });
        let steps = install(&s);
        assert!(steps.contains(&Step::Release {
            prefix: "orbit-alt".into(),
            package: "mailpit".into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::MAILPIT_TARBALL_LINUX_ARM64,
            source: "mailpit".into(),
        }));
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

    pub fn settled(target: MailTarget) -> Stored {
        Stored {
            target: Some(target),
            next: None,
            settled: true,
        }
    }

    #[test]
    fn a_node_uses_its_own_mailpit_until_it_proved_the_fleets() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files::in_folder(dir.path());
        assert_eq!((files.current(), files.open()), (None, vec![]));

        // The port comes from the running Mailpit's own settings, whatever the Hub's settings hold.
        own_mailpit(dir.path(), "10.253.0.1:1125");
        let own = target("10.253.0.1", 1125);
        assert_eq!((files.own(), files.current()), (Some(own), Some(own)));
        assert_eq!((files.open(), files.settled()), (vec![own], None));

        // A target being tried is open, but nothing uses it.
        let fleet = target("10.44.0.17", 1025);
        files
            .store(Stored {
                next: Some(fleet),
                ..Stored::default()
            })
            .unwrap();
        assert_eq!((files.current(), files.settled()), (Some(own), None));
        assert_eq!(files.open(), [fleet, own]);

        std::fs::remove_file(dir.path().join("mailpit.env")).unwrap();
        files.store(settled(fleet)).unwrap();
        assert_eq!(files.settled(), Some(fleet));
        assert_eq!(files.open(), [fleet]);
        files.forget().unwrap();
        files.forget().unwrap();
        assert_eq!(files.current(), None);
    }

    /// Installing the fleet's Mailpit on a node that still runs its own touches none of the own one's names or ports.
    #[test]
    fn the_fleets_mailpit_runs_beside_a_nodes_own() {
        let s = settings("orbit");
        let installed = format!("{:?}", install(&s));
        for name in [
            "orbit-mailpit",
            "/etc/orbit/mailpit.env",
            "/var/lib/orbit/mailpit",
            // Its UI and SMTP are on 127.0.0.1 and the bridge, on any port.
            "127.0.0.1",
        ] {
            assert!(!installed.contains(name), "{name}");
        }
        let link = Step::Remove { path: binary(&s) };
        for (steps, unit) in [
            (uninstall_own(&s, true), "orbit-mailpit.service"),
            (uninstall_fleet(&s, true), "orbit-mail-dev.service"),
        ] {
            assert_eq!(steps[0], Step::RemoveUnit { unit: unit.into() });
            assert!(!steps.contains(&link), "the other one runs from the Tool");
        }
        assert!(uninstall_own(&s, false).contains(&link));
        assert!(uninstall_fleet(&s, false).contains(&link));
    }

    /// The fleet's UI needs its socket while a node's own UI holds the same port, which the old setting allowed.
    #[test]
    fn the_fleets_ui_binds_beside_a_nodes_own_on_the_same_port() {
        assert!(MAILPIT_UI.ip().is_loopback());
        let own = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = own.local_addr().unwrap().port();
        let fleet = std::net::TcpListener::bind((*MAILPIT_UI.ip(), port)).unwrap();
        assert_eq!(fleet.local_addr().unwrap().port(), port);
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
