//! The host port each clone's Conn Server forward holds, and where its private route publishes it.
//!
//! `instance.create` pins the forward on the VM (`--forward <host_port>:3773`), and the VM cannot be asked for it
//! again, so the agent records the reservation beside its state: one small file per Instance. The relay reads it to
//! reach the guest at `127.0.0.1:<host_port>`. The file also names the private address the Gateway advertised for the
//! Instance's Conn Server and the environment id the guest answered, so a restarted agent publishes the route again
//! only to the server it checked (see [`super::route`]). A clone created with Remote Control also records the host port
//! that forwards to the guest's Remote Control (`--forward <port>:3780`) on a fourth line; a clone created before that
//! has three lines, and no Remote Control route. A destroy first marks the Instance as tearing down
//! (`<instance>.closing`), so no reconciliation and no restarted agent publishes it again while the destroy is retried,
//! and removes both files with the VM.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};

/// The lowest port a clone's forward may bind: the host binds it without privilege.
pub(crate) const MIN_PORT: u16 = 1024;

/// One Instance's reservation: the forward's port, the private address its route listens on at that port, the
/// environment id its server answered when the create checked it, and the Remote Control forward's port, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reservation {
    pub(crate) port: u16,
    pub(crate) listen: Ipv4Addr,
    pub(crate) environment: String,
    /// The host port that forwards to the guest's Remote Control; none for a clone created before it had one.
    pub(crate) remote_control: Option<u16>,
}

impl Reservation {
    /// The advertised private endpoint.
    pub(crate) fn private(&self) -> SocketAddrV4 {
        SocketAddrV4::new(self.listen, self.port)
    }

    /// The private endpoint of the guest's Remote Control, on the same address.
    pub(crate) fn remote_control(&self) -> Option<SocketAddrV4> {
        self.remote_control
            .map(|port| SocketAddrV4::new(self.listen, port))
    }
}

/// Distinguish a confirmed orphan deletion from an ordinary destroy still in progress.
const ORPHAN_DELETED: &[u8] = b"orphan-deleted\n";

/// Reservations in a folder of the agent's state.
#[derive(Debug, Clone)]
pub(crate) struct Ports {
    dir: PathBuf,
}

impl Ports {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join("conn-ports"),
        }
    }

    /// Any reservation or teardown in progress prevents maintenance.
    #[cfg(target_os = "macos")]
    pub(super) fn is_empty(&self) -> io::Result<bool> {
        match std::fs::read_dir(&self.dir) {
            Ok(mut entries) => Ok(entries.next().is_none()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
            Err(e) => Err(e),
        }
    }

    fn file(&self, instance: u64) -> PathBuf {
        self.dir.join(instance.to_string())
    }

    fn closing(&self, instance: u64) -> PathBuf {
        self.dir.join(format!("{instance}.closing"))
    }

    /// Marks Instance `instance` as tearing down, durably, before its route closes. Only [`Ports::release`] or a new
    /// reservation clears it.
    pub(crate) fn begin_teardown(&self, instance: u64) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        orbit_atomic_file::publish_file(&self.closing(instance), b"1\n", 0o600)
    }

    /// Keep a retry record until the mirror, link and reservation have all been removed.
    pub(super) fn orphan_deleted(&self, instance: u64) -> io::Result<()> {
        orbit_atomic_file::publish_file(&self.closing(instance), ORPHAN_DELETED, 0o600)
    }

    /// A later create clears the mark when it records its own reservation.
    pub(super) fn orphan_cleanup_pending(&self, instance: u64) -> io::Result<bool> {
        match std::fs::read(self.closing(instance)) {
            Ok(contents) => Ok(contents == ORPHAN_DELETED),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub(super) fn deleted_orphans(&self) -> io::Result<Vec<u64>> {
        let entries = match std::fs::read_dir(&self.dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries?,
        };
        let mut ids = Vec::new();
        for entry in entries {
            let entry = entry?;
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".closing"))
                .and_then(|id| id.parse::<u64>().ok())
                && id > 0
                && entry.path() == self.closing(id)
                && entry.file_type()?.is_file()
                && self.orphan_cleanup_pending(id)?
            {
                ids.push(id);
            }
        }
        Ok(ids)
    }

    /// Whether a destroy of Instance `instance` began and has not finished.
    pub(crate) fn tearing_down(&self, instance: u64) -> bool {
        self.closing(instance).exists()
    }

    /// Records the reservation of Instance `instance`, replacing an earlier one.
    pub(crate) fn reserve(&self, instance: u64, reservation: &Reservation) -> io::Result<()> {
        if !environment_id(&reservation.environment) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the environment id cannot be recorded",
            ));
        }
        if reservation
            .remote_control
            .is_some_and(|port| port < MIN_PORT || port == reservation.port)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the Remote Control port cannot be recorded",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut body = format!(
            "{}\n{}\n{}\n",
            reservation.port, reservation.listen, reservation.environment
        );
        if let Some(port) = reservation.remote_control {
            body.push_str(&format!("{port}\n"));
        }
        orbit_atomic_file::publish_file(&self.file(instance), body.as_bytes(), 0o600)?;
        // A new create starts a new lifecycle.
        remove(&self.closing(instance))
    }

    /// Removes the reservation and its teardown mark. One that is already gone is progress.
    pub(crate) fn release(&self, instance: u64) -> io::Result<()> {
        remove(&self.file(instance))?;
        remove(&self.closing(instance))
    }

    /// The forward port of Instance `instance`, when one is reserved and still valid.
    pub(crate) fn get(&self, instance: u64) -> Option<u16> {
        std::fs::read_to_string(self.file(instance))
            .ok()?
            .lines()
            .next()?
            .trim()
            .parse()
            .ok()
            .filter(|port| *port >= MIN_PORT)
    }

    /// The whole reservation of Instance `instance`. A file that names no private address or environment, such as one
    /// an earlier agent wrote, is none: its route cannot be checked. A file without the Remote Control line, as an agent
    /// wrote it before Remote Control had its own port, is a reservation without one.
    pub(crate) fn reservation(&self, instance: u64) -> Option<Reservation> {
        let text = std::fs::read_to_string(self.file(instance)).ok()?;
        let mut lines = text.lines().map(str::trim);
        let port = lines
            .next()?
            .parse()
            .ok()
            .filter(|port| *port >= MIN_PORT)?;
        let listen = lines.next()?.parse().ok()?;
        let environment = lines.next().filter(|id| environment_id(id))?.to_owned();
        let remote_control = match lines.next() {
            None => None,
            Some(line) => Some(
                line.parse()
                    .ok()
                    .filter(|rc| *rc >= MIN_PORT && *rc != port)?,
            ),
        };
        lines.next().is_none().then_some(Reservation {
            port,
            listen,
            environment,
            remote_control,
        })
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// An environment id as the server's document names it: short, one line, no control character.
fn environment_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reservation(port: u16) -> Reservation {
        Reservation {
            port,
            listen: Ipv4Addr::new(10, 44, 0, 6),
            environment: "env-1".into(),
            remote_control: Some(port + 1),
        }
    }

    #[test]
    fn a_reservation_is_kept_replaced_and_released() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        assert_eq!(ports.get(7), None);
        ports.reserve(7, &reservation(41000)).unwrap();
        assert_eq!(ports.get(7), Some(41000));
        assert_eq!(ports.reservation(7), Some(reservation(41000)));
        assert_eq!(
            ports.reservation(7).unwrap().private(),
            "10.44.0.6:41000".parse().unwrap()
        );
        ports.reserve(7, &reservation(41001)).unwrap();
        assert_eq!(ports.get(7), Some(41001));
        assert_eq!(ports.get(8), None);
        ports.release(7).unwrap();
        assert_eq!(ports.get(7), None);
        assert_eq!(ports.reservation(7), None);
        // Releasing again, with nothing left, is progress.
        ports.release(7).unwrap();
    }

    #[test]
    fn a_teardown_mark_lasts_until_release_or_a_new_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(7, &reservation(41000)).unwrap();
        ports.begin_teardown(7).unwrap();
        assert!(ports.tearing_down(7));
        assert!(!ports.tearing_down(8));
        // The reservation stays for the destroy's retry, and a new view of the state folder sees the mark.
        assert_eq!(
            Ports::new(dir.path()).reservation(7),
            Some(reservation(41000))
        );
        assert!(Ports::new(dir.path()).tearing_down(7));
        ports.release(7).unwrap();
        assert!(!ports.tearing_down(7));
        ports.begin_teardown(7).unwrap();
        ports.reserve(7, &reservation(41000)).unwrap();
        assert!(!ports.tearing_down(7));
    }

    #[test]
    fn a_damaged_privileged_or_partial_reservation_is_no_route() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        let mut privileged = reservation(80);
        privileged.remote_control = None;
        ports.reserve(1, &privileged).unwrap();
        assert_eq!(ports.get(1), None);
        assert_eq!(ports.reservation(1), None);
        std::fs::write(ports.file(2), "not a port").unwrap();
        assert_eq!(ports.get(2), None);
        // A port alone, as an earlier agent recorded it, still reaches the guest but names no route.
        std::fs::write(ports.file(3), "41000\n").unwrap();
        assert_eq!(ports.get(3), Some(41000));
        assert_eq!(ports.reservation(3), None);
        std::fs::write(ports.file(4), "41000\nnot-an-address\nenv-1\n").unwrap();
        assert_eq!(ports.reservation(4), None);
        std::fs::write(ports.file(5), "41000\n10.44.0.6\nenv-1\nextra\n").unwrap();
        assert_eq!(ports.reservation(5), None);
        std::fs::write(ports.file(5), "41000\n10.44.0.6\nenv-1\n41001\nextra\n").unwrap();
        assert_eq!(ports.reservation(5), None);
        std::fs::write(ports.file(5), "41000\n10.44.0.6\nenv-1\n41000\n").unwrap();
        assert_eq!(ports.reservation(5), None);
        std::fs::write(ports.file(5), "41000\n10.44.0.6\nenv-1\n80\n").unwrap();
        assert_eq!(ports.reservation(5), None);
        let mut bad = reservation(41000);
        bad.environment = "two words".into();
        assert!(ports.reserve(6, &bad).is_err());
        for port in [80, 41000] {
            let mut bad = reservation(41000);
            bad.remote_control = Some(port);
            assert!(ports.reserve(6, &bad).is_err(), "{port}");
        }
    }

    #[test]
    fn remote_control_reservation_holds_two_ports_and_an_old_record_loads_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let ports = Ports::new(dir.path());
        ports.reserve(7, &reservation(41000)).unwrap();
        let both = ports.reservation(7).unwrap();
        assert_eq!(both.remote_control, Some(41001));
        assert_eq!(
            both.remote_control(),
            Some("10.44.0.6:41001".parse().unwrap())
        );
        assert_eq!(
            ports.get(7),
            Some(41000),
            "the relay still reads the Conn port"
        );
        assert_eq!(
            std::fs::read_to_string(ports.file(7)).unwrap(),
            "41000\n10.44.0.6\nenv-1\n41001\n"
        );
        // A clone created before Remote Control had its own port: three lines, no Remote Control.
        std::fs::write(ports.file(8), "41002\n10.44.0.6\nenv-8\n").unwrap();
        let old = ports.reservation(8).unwrap();
        assert_eq!(
            old,
            Reservation {
                port: 41002,
                listen: Ipv4Addr::new(10, 44, 0, 6),
                environment: "env-8".into(),
                remote_control: None,
            }
        );
        assert_eq!(old.remote_control(), None);
        // Written again without one, it stays a three-line record.
        ports.reserve(8, &old).unwrap();
        assert_eq!(
            std::fs::read_to_string(ports.file(8)).unwrap(),
            "41002\n10.44.0.6\nenv-8\n"
        );
    }
}
